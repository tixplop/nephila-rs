//! Stockage SQLite du graphe dans `<dépôt>/.nephila/graph.db` (DEC-009, DEC-010).

use std::borrow::Borrow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::config::DbConfig;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};

use crate::filter::{EnrichScope, FileType};
use crate::llm::enrich::{Concept, Enrichment, PromptVersions};

use crate::error::{Error, Result};

mod cache;
pub(crate) mod prepare;
use crate::model::{
    Edge, EdgeKind, FileRecord, FileState, Node, NodeKind, Ref, RefOrigin, SubKind,
};
pub(crate) use cache::temp_path;
#[cfg(test)]
#[cfg(test)]
pub(crate) use prepare::preparations_on_thread;
pub use prepare::{prepare_raw, prepare_structure, PreparedRef, PreparedStructure};

/// Instant courant en millisecondes depuis l'epoch.
fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// Version du schéma, stockée dans `PRAGMA user_version`.
pub const SCHEMA_VERSION: i32 = 17;

/// Dernier schéma sans `qualified_rev`, migré sur place (DEC-066).
const SCHEMA_WITHOUT_REV: i32 = 5;

/// Dernier schéma avec `refs.context`, `AUTOINCREMENT` et les index allégés au schéma 7, migré
/// sur place (DEC-073).
const SCHEMA_WITH_REF_CONTEXT: i32 = 6;

/// Dernier schéma sans clé, tête ni statut des références ni marqueur `meta.resolution`, migré
/// sur place (DEC-076).
const SCHEMA_WITH_FILE_CONTEXTS: i32 = 7;

/// Déclaration de `node_communities`, identique au caractère près à celle de `schema.sql` (DEC-123).
const NODE_COMMUNITIES_DDL: &str = "CREATE TABLE node_communities (\n    node      TEXT PRIMARY KEY REFERENCES nodes(id) ON DELETE CASCADE,\n    community INTEGER NOT NULL\n) WITHOUT ROWID;";

/// Dernier schéma sans les tables `communities` et `node_communities`, migré sur place
/// (DEC-120).
const SCHEMA_WITHOUT_COMMUNITIES: i32 = 8;

/// Dernier schéma sans `enrichments.language`, migré sur place (DEC-138).
const SCHEMA_WITHOUT_ENRICH_LANGUAGE: i32 = 9;

/// Déclaration de `enrich_calls`, identique au caractère près à celle de `schema.sql` (DEC-173).
const ENRICH_CALLS_DDL: &str = "CREATE TABLE enrich_calls (\n    path     TEXT NOT NULL,\n    call_key TEXT NOT NULL,\n    payload  TEXT NOT NULL,\n    PRIMARY KEY (path, call_key)\n) WITHOUT ROWID;";

/// Dernier schéma sans la table `enrich_calls`, migré sur place (DEC-173).
const SCHEMA_WITHOUT_ENRICH_CALLS: i32 = 10;

/// Dernier schéma sans `declarations.doc`, migré sur place (DEC-180).
const SCHEMA_WITHOUT_DECLARATION_DOC: i32 = 11;

/// Déclaration de `enrichments` au schéma 13 (sans `served_model`), pour la migration 12 -> 13
/// (DEC-190) ; 14 -> 15 ajoute la colonne.
const ENRICHMENTS_DDL_13: &str = "CREATE TABLE enrichments (\n    path           TEXT NOT NULL,\n    content_hash   TEXT NOT NULL,\n    model          TEXT NOT NULL,\n    prompt_version INTEGER NOT NULL,\n    payload        TEXT NOT NULL,\n    language       TEXT NOT NULL,\n    used_at        INTEGER NOT NULL,\n    PRIMARY KEY (path, content_hash, model, prompt_version, language)\n);";

/// Déclaration de `enrichments` du schéma courant, identique au caractère près à celle de
/// `schema.sql` (DEC-190, DEC-208).
const ENRICHMENTS_DDL: &str = "CREATE TABLE enrichments (\n    path           TEXT NOT NULL,\n    content_hash   TEXT NOT NULL,\n    model          TEXT NOT NULL,\n    prompt_version INTEGER NOT NULL,\n    payload        TEXT NOT NULL,\n    language       TEXT NOT NULL,\n    used_at        INTEGER NOT NULL, served_model TEXT, nodes_hash TEXT,\n    PRIMARY KEY (path, content_hash, model, prompt_version, language)\n);";

/// Dernier schéma sans `enrichments.used_at` (une seule entrée par chemin), migré sur place
/// (DEC-190).
const SCHEMA_WITHOUT_USED_AT: i32 = 12;

/// Déclaration de `subsystem_names`, identique au caractère près à celle de `schema.sql` (DEC-196).
const SUBSYSTEM_NAMES_DDL: &str = "CREATE TABLE subsystem_names (\n    fingerprint TEXT PRIMARY KEY,\n    name        TEXT NOT NULL,\n    description TEXT NOT NULL\n);";

/// Dernier schéma sans `communities.description` ni table `subsystem_names`, migré sur place
/// (DEC-196).
const SCHEMA_WITHOUT_SUBSYSTEMS: i32 = 13;

/// Dernier schéma sans `enrichments.served_model`, migré sur place (DEC-208).
const SCHEMA_WITHOUT_SERVED_MODEL: i32 = 14;

/// Table plein texte `nodes_fts` et ses trois déclencheurs, identiques au caractère près à ceux de
/// `schema.sql` (DEC-217).
const NODES_FTS_DDL: &str = "CREATE VIRTUAL TABLE nodes_fts USING fts5(short, qualified, summary, content='nodes', tokenize='unicode61 remove_diacritics 2');
CREATE TRIGGER nodes_fts_ai AFTER INSERT ON nodes BEGIN
    INSERT INTO nodes_fts(rowid, short, qualified, summary) VALUES (new.rowid, new.short, new.qualified, new.summary);
END;
CREATE TRIGGER nodes_fts_ad AFTER DELETE ON nodes BEGIN
    INSERT INTO nodes_fts(nodes_fts, rowid, short, qualified, summary) VALUES ('delete', old.rowid, old.short, old.qualified, old.summary);
END;
CREATE TRIGGER nodes_fts_au AFTER UPDATE OF short, qualified, summary ON nodes BEGIN
    INSERT INTO nodes_fts(nodes_fts, rowid, short, qualified, summary) VALUES ('delete', old.rowid, old.short, old.qualified, old.summary);
    INSERT INTO nodes_fts(rowid, short, qualified, summary) VALUES (new.rowid, new.short, new.qualified, new.summary);
END;";

/// Dernier schéma sans l'index plein texte `nodes_fts`, migré sur place (DEC-217).
const SCHEMA_WITHOUT_TEXT_INDEX: i32 = 15;

/// Dernier schéma sans `enrichments.nodes_hash`, migré sur place (DEC-222).
const SCHEMA_WITHOUT_NODES_HASH: i32 = 16;

/// Nombre de lignes gardées dans `subsystem_names` (AC-262-6).
const SUBSYSTEM_NAMES_KEPT: i64 = 5000;

/// Valeurs de `meta.resolution` (DEC-076) : le graphe est-il le résultat d'une passe terminée ?
const RESOLUTION_DONE: &str = "à jour";
const RESOLUTION_PENDING: &str = "à résoudre";

/// Références du schéma 7 : le contexte d'une référence d'analyse est celui de son fichier.
const REFS_SQL: &str = "SELECT r.source, r.kind, r.target_name,
        CASE WHEN r.origin = 'parse' THEN c.context END, r.origin
     FROM refs r LEFT JOIN file_contexts c ON c.file = r.file ORDER BY r.id";
/// Références des schémas 5 et 6 (0.20.0), pour l'ouverture en lecture seule.
const REFS_LEGACY_SQL: &str =
    "SELECT source, kind, target_name, context, origin FROM refs ORDER BY id";

/// Références avec fichier et origine, sans contexte (REQ-063).
const FILE_REFS_SQL: &str =
    "SELECT id, source, kind, target_name, origin, file FROM refs ORDER BY id";
/// Contextes d'imports par fichier du schéma 7.
const FILE_CONTEXTS_SQL: &str = "SELECT file, context FROM file_contexts";
/// Contextes des schémas 5 et 6, regroupés par fichier (lecture seule).
const FILE_CONTEXTS_LEGACY_SQL: &str = "SELECT file, min(context) FROM refs
     WHERE origin = 'parse' AND context IS NOT NULL GROUP BY file";

/// Référence avec son fichier et son origine ; le contexte d'imports est lu à part
/// (`Store::file_contexts`), une fois par fichier.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRef {
    /// Identifiant de la référence (`refs.id`).
    pub id: i64,
    /// Référence, `context` à `None`.
    pub r: Ref,
    pub origin: RefOrigin,
    pub file: String,
}

/// Requêtes de résolution d'un nom (DEC-066), toutes sur index.
pub(crate) const RESOLVE_ID: &str =
    "SELECT id, kind, qualified, short, file, subkind, summary FROM nodes WHERE id = ?1";
pub(crate) const RESOLVE_QUALIFIED: &str =
    "SELECT id, kind, qualified, short, file, subkind, summary FROM nodes WHERE qualified = ?1";
pub(crate) const RESOLVE_SHORT: &str =
    "SELECT id, kind, qualified, short, file, subkind, summary FROM nodes WHERE short = ?1";
/// Suffixe : `?1` = inverse du nom suivi du caractère de frontière, `?2` = le même avec le
/// caractère suivant (comparaison binaire = ordre des points de code en UTF-8).
pub(crate) const RESOLVE_SUFFIX: &str =
    "SELECT id, kind, qualified, short, file, subkind, summary FROM nodes
     WHERE qualified_rev >= ?1 AND qualified_rev < ?2";
/// Requête de la 0.18.0, pour un schéma 5 ouvert en lecture seule.
pub(crate) const RESOLVE_LEGACY: &str =
    "SELECT id, kind, qualified, short, file, subkind, summary FROM nodes
     WHERE id = ?1 OR qualified = ?1 OR short = ?1
        OR (length(qualified) > length(?1) AND substr(qualified, -length(?1)) = ?1)
     ORDER BY id";
/// Caractères de frontière de segment et leur successeur immédiat.
const RESOLVE_BOUNDARIES: [(char, char); 4] = [('.', '/'), ('#', '$'), ('/', '0'), (':', ';')];

const SCHEMA: &str = include_str!("schema.sql");

/// Requêtes de la passe de résolution incrémentale (DEC-077), partagées avec le test d'AC-066-4
/// (`EXPLAIN QUERY PLAN`) : toutes sur index, sauf le chargement des nœuds de l'index de
/// résolution et les deux comptes (agrégats calculés par SQLite sur des index).
pub(crate) const RESOLVE_NODES: &str = "SELECT id, kind, qualified, short, file FROM nodes";
pub(crate) const REF_SOURCES_BY_KEY: &str =
    "SELECT DISTINCT source FROM refs WHERE target_key = ?1";
pub(crate) const REF_SOURCES_BY_HEAD: &str =
    "SELECT DISTINCT source FROM refs WHERE target_head = ?1";
pub(crate) const REF_SOURCES_BY_FILE: &str = "SELECT DISTINCT source FROM refs WHERE file = ?1";
pub(crate) const REFS_OF_SOURCE: &str = "SELECT id, kind, target_name, origin, file, unresolved
     FROM refs WHERE source = ?1 ORDER BY id";
pub(crate) const FILE_CONTEXT: &str = "SELECT context FROM file_contexts WHERE file = ?1";
pub(crate) const DECLARING_FILES: &str = "SELECT file FROM declarations WHERE node = ?1";
pub(crate) const DECLARED_NODES: &str = "SELECT node FROM declarations WHERE file = ?1";
pub(crate) const STORED_REF_EDGES: &str =
    "SELECT target, kind FROM edges WHERE source = ?1 AND kind <> 'contains'";
pub(crate) const STORED_CONTAINS: &str =
    "SELECT source FROM edges WHERE target = ?1 AND kind = 'contains'";
pub(crate) const INSERT_EDGE: &str =
    "INSERT OR IGNORE INTO edges(source, target, kind) VALUES (?1, ?2, ?3)";
pub(crate) const DELETE_EDGE: &str =
    "DELETE FROM edges WHERE source = ?1 AND target = ?2 AND kind = ?3";
pub(crate) const INSERT_DEPENDENCY: &str =
    "INSERT OR IGNORE INTO nodes(id, kind, qualified, short, file, subkind, summary, qualified_rev)
     VALUES (?1, 'dependency', ?2, ?3, NULL, NULL, NULL, ?4)";
pub(crate) const DEPENDS_ON_ENTERING: &str =
    "SELECT 1 FROM edges WHERE target = ?1 AND kind = 'depends_on' LIMIT 1";
/// Sources des liens `depends_on` qui visent une cible (`idx_edges_target`).
pub(crate) const DEPENDS_ON_SOURCES: &str =
    "SELECT source FROM edges WHERE target = ?1 AND kind = 'depends_on'";
pub(crate) const DELETE_DEPENDENCY: &str = "DELETE FROM nodes WHERE id = ?1 AND kind = 'dependency'
     AND NOT EXISTS (SELECT 1 FROM declarations WHERE node = ?1)";
pub(crate) const SET_UNRESOLVED: &str = "UPDATE refs SET unresolved = ?2 WHERE id = ?1";
pub(crate) const COUNT_EDGES: &str = "SELECT COUNT(*) FROM edges";
pub(crate) const COUNT_UNRESOLVED: &str = "SELECT count(*) FROM refs WHERE unresolved = 1";
/// Liens `depends_on` sortants d'un module (clé primaire).
pub(crate) const SUMMARY_DEPENDS_ON: &str =
    "SELECT target FROM edges WHERE source = ?1 AND kind = 'depends_on'";
/// Les dix nœuds de plus haut degré (agrégat sur les deux index couvrants de `edges` ; un lien
/// d'un nœud vers lui-même compte deux fois), égalités départagées par identifiant.
pub(crate) const SUMMARY_TOP_DEGREES: &str = "SELECT id, SUM(n) AS degree FROM (
         SELECT source AS id, COUNT(*) AS n FROM edges GROUP BY source
         UNION ALL
         SELECT target AS id, COUNT(*) AS n FROM edges GROUP BY target)
     GROUP BY id ORDER BY degree DESC, id LIMIT ?1";
/// Nombre de mentions de chaque concept mentionné (intervalle `concept:` de `idx_edges_target`).
pub(crate) const SUMMARY_MENTIONS: &str = "SELECT target, COUNT(*) FROM edges
     WHERE target >= 'concept:' AND target < 'concept;' AND kind = 'mentions' GROUP BY target";
/// Toutes les requêtes ci-dessus, nommées.
#[cfg(test)]
pub(crate) const INCREMENTAL_QUERIES: [(&str, &str); 22] = [
    ("RESOLVE_NODES", RESOLVE_NODES),
    ("REF_SOURCES_BY_KEY", REF_SOURCES_BY_KEY),
    ("REF_SOURCES_BY_HEAD", REF_SOURCES_BY_HEAD),
    ("REF_SOURCES_BY_FILE", REF_SOURCES_BY_FILE),
    ("REFS_OF_SOURCE", REFS_OF_SOURCE),
    ("FILE_CONTEXT", FILE_CONTEXT),
    ("DECLARING_FILES", DECLARING_FILES),
    ("DECLARED_NODES", DECLARED_NODES),
    ("STORED_REF_EDGES", STORED_REF_EDGES),
    ("STORED_CONTAINS", STORED_CONTAINS),
    ("INSERT_EDGE", INSERT_EDGE),
    ("DELETE_EDGE", DELETE_EDGE),
    ("INSERT_DEPENDENCY", INSERT_DEPENDENCY),
    ("DEPENDS_ON_ENTERING", DEPENDS_ON_ENTERING),
    ("DEPENDS_ON_SOURCES", DEPENDS_ON_SOURCES),
    ("DELETE_DEPENDENCY", DELETE_DEPENDENCY),
    ("SET_UNRESOLVED", SET_UNRESOLVED),
    ("COUNT_EDGES", COUNT_EDGES),
    ("COUNT_UNRESOLVED", COUNT_UNRESOLVED),
    ("SUMMARY_DEPENDS_ON", SUMMARY_DEPENDS_ON),
    ("SUMMARY_TOP_DEGREES", SUMMARY_TOP_DEGREES),
    ("SUMMARY_MENTIONS", SUMMARY_MENTIONS),
];

/// Ce que la fermeture d'une passe de résolution rend (DEC-120) : le résumé global sérialisé avec
/// son horodatage, et les communautés calculées sur le graphe final de la passe, écrites par
/// `replace_communities_tx` avant le résumé.
#[derive(Debug)]
pub(crate) struct PassSummary {
    pub text: String,
    pub computed_at: i64,
    pub communities: Vec<CommunityRow>,
    /// Couples (nœud, numéro de communauté).
    pub members: Vec<(String, i64)>,
}

/// Ce qu'une passe incrémentale écrit (DEC-077 point 3), calculé par `resolve`.
#[derive(Debug, Default)]
pub(crate) struct IncrementalWrite {
    /// Nœuds `dependency` visés par les `depends_on` réévalués (créés s'ils manquent).
    pub dependencies: Vec<Node>,
    /// Par source réévaluée : ses liens sortants voulus, hors `contains`.
    pub sources: Vec<(String, Vec<Edge>)>,
    /// Par cible réévaluée : ses liens `contains` entrants voulus.
    pub contained: Vec<(String, Vec<Edge>)>,
    /// Statut des références dont il change (identifiant, non résolue).
    pub statuses: Vec<(i64, bool)>,
}

/// Nom qualifié aux caractères Unicode inversés : valeur de `nodes.qualified_rev`. Seule
/// fonction de calcul, appelée à chaque écriture d'un nœud.
pub fn reverse_qualified(qualified: &str) -> String {
    qualified.chars().rev().collect()
}

/// Capacité du cache de requêtes préparées de chaque connexion (REQ-061).
const STATEMENT_CACHE_CAPACITY: usize = 64;

/// Attente maximale d'un verrou SQLite.
const BUSY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Réglages de toute ouverture du graphe (REQ-300, DEC-233), posés avant d'y lire ou d'y écrire :
/// le fichier peut venir d'un dépôt cloné, son schéma n'est pas approuvé.
fn distrust_file(conn: &Connection) -> Result<()> {
    for config in [
        DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER,
        DbConfig::SQLITE_DBCONFIG_TRUSTED_SCHEMA,
    ] {
        conn.set_db_config(config, false).map_err(db_err)?;
    }
    conn.pragma_update(None, "cell_size_check", "ON")
        .map_err(db_err)?;
    conn.pragma_update(None, "mmap_size", 0).map_err(db_err)
}

/// Réglages communs des ouvertures en écriture (REQ-059), posés avant tout contrôle de version
/// ou migration. En WAL, `synchronous = NORMAL` ne perd jamais la cohérence de la base (au pire
/// les dernières transactions en cas de coupure) et évite un fsync par transaction.
fn configure_write(conn: &Connection) -> Result<()> {
    conn.busy_timeout(BUSY_TIMEOUT).map_err(db_err)?;
    conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
    conn.pragma_update(None, "synchronous", "NORMAL")
        .map_err(db_err)?;
    conn.pragma_update(None, "cache_size", -262_144)
        .map_err(db_err)?;
    conn.pragma_update(None, "temp_store", "MEMORY")
        .map_err(db_err)?;
    conn.pragma_update(None, "foreign_keys", "ON")
        .map_err(db_err)?;
    Ok(())
}

#[cfg(test)]
thread_local! {
    static COMMITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static PROJECTIONS: std::cell::RefCell<std::collections::HashMap<String, u64>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    /// Lignes de `nodes`, lignes de `edges`, passes complètes, passes incrémentales, références
    /// réévaluées (REQ-066, hypothèse « mesure »).
    static STORE_READS: std::cell::Cell<[u64; 6]> = const { std::cell::Cell::new([0; 6]) };
}

#[cfg(test)]
const NODE_ROWS: usize = 0;
#[cfg(test)]
const EDGE_ROWS: usize = 1;
#[cfg(test)]
const FULL_PASSES: usize = 2;
#[cfg(test)]
const INCREMENTAL_PASSES: usize = 3;
#[cfg(test)]
const REFS_REEVALUATED: usize = 4;
#[cfg(test)]
const COMMUNITY_PAIRS: usize = 5;

/// Ajoute `n` au compteur de diagnostic `slot`.
#[cfg(test)]
fn bump(slot: usize, n: usize) {
    STORE_READS.with(|c| {
        let mut v = c.get();
        v[slot] += n as u64;
        c.set(v);
    });
}

/// Compte des lignes de `nodes` rendues par une lecture du stockage (lecture de la passe
/// comprise ; un agrégat ne compte pas).
#[inline]
pub(crate) fn note_node_rows(_n: usize) {
    #[cfg(test)]
    bump(NODE_ROWS, _n);
}

/// Compte des lignes de `edges` rendues par une lecture du stockage.
#[inline]
pub(crate) fn note_edge_rows(_n: usize) {
    #[cfg(test)]
    bump(EDGE_ROWS, _n);
}

/// Compte des paires (source, cible) lues pour le calcul des communautés d'une passe incrémentale
/// (REQ-129) : compteur à part, hors des lignes de `edges` rendues (AC-067-2).
#[inline]
pub(crate) fn note_community_pairs(_n: usize) {
    #[cfg(test)]
    bump(COMMUNITY_PAIRS, _n);
}

/// Une passe de résolution a eu lieu (`incremental` : passe incrémentale, sinon complète).
#[inline]
pub(crate) fn note_pass(_incremental: bool) {
    #[cfg(test)]
    bump(
        if _incremental {
            INCREMENTAL_PASSES
        } else {
            FULL_PASSES
        },
        1,
    );
}

/// `n` références réévaluées par une passe.
#[inline]
pub(crate) fn note_refs_reevaluated(_n: usize) {
    #[cfg(test)]
    bump(REFS_REEVALUATED, _n);
}

/// Compteurs de diagnostic du fil courant, lus par les tests seulement.
#[cfg(test)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Diagnostics {
    commits: u64,
    projections: std::collections::HashMap<String, u64>,
    counters: [u64; 6],
}

#[cfg(test)]
impl Diagnostics {
    /// Transactions d'écriture du `Store` validées depuis la dernière remise à zéro.
    pub fn commits(&self) -> u64 {
        self.commits
    }

    /// Nombre de projections exécutées pour le nœud `id`.
    pub fn projections(&self, id: &str) -> u64 {
        self.projections.get(id).copied().unwrap_or(0)
    }

    /// Nombre total de projections exécutées.
    pub fn total_projections(&self) -> u64 {
        self.projections.values().sum()
    }

    /// Lignes de la table `nodes` rendues par les lectures du stockage.
    pub fn node_rows_read(&self) -> u64 {
        self.counters[NODE_ROWS]
    }

    /// Lignes de la table `edges` rendues par les lectures du stockage.
    pub fn edge_rows_read(&self) -> u64 {
        self.counters[EDGE_ROWS]
    }

    /// Paires lues pour le calcul des communautés (hors lignes de `edges` rendues).
    pub fn community_pairs_read(&self) -> u64 {
        self.counters[COMMUNITY_PAIRS]
    }

    /// Passes de résolution complètes.
    pub fn full_passes(&self) -> u64 {
        self.counters[FULL_PASSES]
    }

    /// Passes de résolution incrémentales.
    pub fn incremental_passes(&self) -> u64 {
        self.counters[INCREMENTAL_PASSES]
    }

    /// Références réévaluées par les passes.
    pub fn refs_reevaluated(&self) -> u64 {
        self.counters[REFS_REEVALUATED]
    }
}

#[cfg(test)]
pub(crate) fn diagnostics() -> Diagnostics {
    Diagnostics {
        commits: COMMITS.with(std::cell::Cell::get),
        projections: PROJECTIONS.with(|p| p.borrow().clone()),
        counters: STORE_READS.with(std::cell::Cell::get),
    }
}

#[cfg(test)]
pub(crate) fn reset_diagnostics() {
    COMMITS.with(|c| c.set(0));
    PROJECTIONS.with(|p| p.borrow_mut().clear());
    STORE_READS.with(|c| c.set([0; 6]));
}

/// Valide une transaction d'écriture et la compte.
fn commit_counted(tx: rusqlite::Transaction<'_>) -> Result<()> {
    tx.commit().map_err(db_err)?;
    #[cfg(test)]
    COMMITS.with(|c| c.set(c.get() + 1));
    Ok(())
}

fn db_err(e: rusqlite::Error) -> Error {
    Error::Message(format!("base du graphe : {e}"))
}

/// Chemin du fichier de base pour un dépôt.
pub fn db_path(repo: &Path) -> PathBuf {
    repo.join(".nephila").join("graph.db")
}

/// Chemins examinés par `ensure_no_symlink`, relatifs au dépôt, dans l'ordre fixe de DEC-102 :
/// `.nephila` d'abord, les autres seulement si c'est un dossier réel.
const GUARDED_PATHS: [&str; 6] = [
    ".nephila",
    ".nephila/graph.db",
    ".nephila/lock",
    ".nephila/graph.db-wal",
    ".nephila/graph.db-shm",
    ".nephila/graph.db-journal",
];

/// Erreur E-23 pour un chemin relatif au dépôt qui est un lien symbolique.
pub(crate) fn symlink_refusal(rel: &str) -> Error {
    Error::Message(format!("{rel} est un lien symbolique ; supprimez-le"))
}

/// Refuse un `.nephila` ou un de ses fichiers qui est un lien symbolique (REQ-098, E-23), sans
/// suivre aucun lien. Un chemin absent n'est pas une erreur. À appeler avant toute création ou
/// ouverture du verrou et de la base.
pub fn ensure_no_symlink(repo: &Path) -> Result<()> {
    let is_link = |rel: &str| {
        std::fs::symlink_metadata(repo.join(rel))
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
    };
    let fail = |rel: &str| Err(symlink_refusal(rel));
    if is_link(GUARDED_PATHS[0]) {
        return fail(GUARDED_PATHS[0]);
    }
    let real_dir = std::fs::symlink_metadata(repo.join(GUARDED_PATHS[0]))
        .map(|m| m.file_type().is_dir())
        .unwrap_or(false);
    if !real_dir {
        return Ok(());
    }
    match GUARDED_PATHS[1..].iter().find(|rel| is_link(rel)) {
        Some(rel) => fail(rel),
        None => Ok(()),
    }
}

/// Lot du fournisseur en cours (REQ-215) : jamais la clé, ni l'adresse en clair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrichBatch {
    pub id: String,
    pub provider: String,
    /// Empreinte de l'adresse du serveur (`address_fingerprint`).
    pub address: String,
}

/// Empreinte BLAKE3, en hexadécimal, de l'adresse d'un serveur (une `base_url` peut porter un jeton).
pub fn address_fingerprint(address: &str) -> String {
    blake3::hash(address.as_bytes()).to_hex().to_string()
}

pub struct Store {
    conn: Connection,
    read_only: bool,
    /// Version du schéma lue à l'ouverture (5 possible en lecture seule, DEC-066).
    version: i32,
    /// Base fraîche (DEC-075) : posé par `reset_with_pending_files`, tombe à la première écriture
    /// qui n'est pas une écriture de structure.
    fresh: bool,
    /// Fichiers dont la structure a été écrite depuis le vidage (base fraîche seulement).
    written: std::collections::HashSet<String>,
    /// `meta.resolution` vaut déjà `à résoudre` (DEC-076) : la première écriture après une passe
    /// ou l'ouverture l'écrit, les suivantes non.
    stale: bool,
    /// Journal des changements écrits depuis la dernière passe terminée (DEC-077) : `None` quand
    /// le graphe n'est pas marqué `à jour`.
    log: Option<ChangeLog>,
    /// Versions du prompt d'enrichissement par famille (REQ-193) ; remplaçables par les tests.
    prompt_versions: PromptVersions,
    /// Entrées d'enrichissement orphelines (chemin absent de `files`) puis sources indexées de même
    /// contenu qu'un autre fichier : empreinte de contenu → chemins triés (REQ-257, REQ-292,
    /// DEC-188, DEC-224). Vide tant que `load_orphan_enrichments` n'est pas appelée.
    orphans: Orphans,
}

/// Candidats à la reprise ou à la copie d'un enrichissement, par empreinte de contenu : chemin et
/// `true` pour une source indexée (REQ-292), `false` pour une orpheline (REQ-257).
type Orphans = HashMap<String, Vec<(String, bool)>>;

/// Ce que le stockage retient des écritures faites depuis la dernière passe terminée (DEC-077,
/// point 1). Les ensembles se cumulent d'une transaction validée à l'autre, sans annulation
/// mutuelle (un nœud inséré puis supprimé figure dans les deux : la passe lit plus, jamais moins).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ChangeLog {
    /// Identifiants insérés dans `nodes` (dépendances dérivées créées par une passe comprises).
    pub(crate) inserted: std::collections::BTreeSet<String>,
    /// Identifiants supprimés de `nodes` (dépendances dérivées supprimées par une passe comprises).
    pub(crate) deleted: std::collections::BTreeSet<String>,
    /// Identifiants dont l'ensemble des déclarations a changé : différence nette par transaction
    /// de fichier entre les nœuds déclarés avant et après (un résumé seul ne compte pas ; un nœud
    /// inséré ou supprimé y figure aussi).
    pub(crate) declarations_changed: std::collections::BTreeSet<String>,
    /// Fichiers dont des références ont été écrites ou retirées.
    pub(crate) files: std::collections::BTreeSet<String>,
    /// Sources distinctes des références retirées.
    pub(crate) removed_sources: std::collections::BTreeSet<String>,
}

impl ChangeLog {
    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        *self == ChangeLog::default()
    }

    fn merge(&mut self, other: ChangeLog) {
        self.inserted.extend(other.inserted);
        self.deleted.extend(other.deleted);
        self.declarations_changed.extend(other.declarations_changed);
        self.files.extend(other.files);
        self.removed_sources.extend(other.removed_sources);
    }
}

/// État d'une transaction de fichier : identifiants touchés (à projeter, DEC-075) et, si le
/// journal est tenu (`track`), les changements qu'elle apporte.
struct Touched {
    ids: std::collections::BTreeSet<String>,
    track: bool,
    /// Nœuds déclarés par le fichier avant la première libération (journal seulement).
    declared_before: Option<std::collections::BTreeSet<String>>,
    log: ChangeLog,
}

impl Touched {
    fn new(track: bool) -> Touched {
        Touched {
            ids: std::collections::BTreeSet::new(),
            track,
            declared_before: None,
            log: ChangeLog::default(),
        }
    }

    fn insert(&mut self, id: String) {
        self.ids.insert(id);
    }

    fn extend<I: IntoIterator<Item = String>>(&mut self, ids: I) {
        self.ids.extend(ids);
    }
}

impl Store {
    fn new(conn: Connection, read_only: bool) -> Store {
        Store {
            conn,
            read_only,
            version: SCHEMA_VERSION,
            fresh: false,
            written: std::collections::HashSet::new(),
            stale: true,
            log: None,
            prompt_versions: PromptVersions::CURRENT,
            orphans: HashMap::new(),
        }
    }

    /// Remplace les versions de prompt (tests de REQ-193).
    #[cfg(test)]
    fn set_prompt_versions(&mut self, v: PromptVersions) {
        self.prompt_versions = v;
    }

    /// Lit `meta.resolution` à l'ouverture en écriture : tout autre état que `à jour` compte
    /// comme « à résoudre ».
    fn load_resolution_marker(&mut self) -> Result<()> {
        let value = self.read_resolution_marker()?;
        self.stale = value.as_deref() != Some(RESOLUTION_DONE);
        self.log = (!self.stale).then(ChangeLog::default);
        Ok(())
    }

    /// Journal des changements depuis la dernière passe terminée ; `None` si le graphe n'est pas
    /// marqué `à jour` (ouverture d'un graphe `à résoudre`, vidage d'un `build`).
    pub(crate) fn change_log(&self) -> Option<&ChangeLog> {
        self.log.as_ref()
    }

    fn merge_log(&mut self, log: ChangeLog) {
        if let Some(l) = &mut self.log {
            l.merge(log);
        }
    }

    fn end_fresh(&mut self) {
        self.fresh = false;
        self.written.clear();
    }

    /// Ouvre le graphe en écriture, en le créant (dossier `.nephila/`, schéma, WAL) si besoin.
    pub fn open_or_create(repo: &Path) -> Result<Store> {
        ensure_no_symlink(repo)?;
        let path = db_path(repo);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| {
                Error::Message(format!("impossible de créer {} : {e}", dir.display()))
            })?;
        }
        let conn = Connection::open(&path).map_err(db_err)?;
        distrust_file(&conn)?;
        // Avant le passage en WAL, qui peut lui-même rencontrer un verrou.
        conn.busy_timeout(BUSY_TIMEOUT).map_err(db_err)?;
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(db_err)?;
        configure_write(&conn)?;
        let mut store = Store::new(conn, false);
        match store.user_version()? {
            0 => store.create_schema()?,
            v if v == SCHEMA_VERSION => {}
            SCHEMA_WITHOUT_REV
            | SCHEMA_WITH_REF_CONTEXT
            | SCHEMA_WITH_FILE_CONTEXTS
            | SCHEMA_WITHOUT_COMMUNITIES
            | SCHEMA_WITHOUT_ENRICH_LANGUAGE
            | SCHEMA_WITHOUT_ENRICH_CALLS
            | SCHEMA_WITHOUT_DECLARATION_DOC
            | SCHEMA_WITHOUT_USED_AT
            | SCHEMA_WITHOUT_SUBSYSTEMS
            | SCHEMA_WITHOUT_SERVED_MODEL
            | SCHEMA_WITHOUT_TEXT_INDEX
            | SCHEMA_WITHOUT_NODES_HASH => store.migrate_to_current()?,
            // Schéma plus ancien : build repart de zéro, on le recrée.
            v if v > 0 && v < SCHEMA_VERSION => store.recreate_schema()?,
            v => return Err(version_error(v)),
        }
        store.finish_write_opening()?;
        Ok(store)
    }

    /// Ouvre en écriture un graphe existant, sans rien créer ni migrer : un schéma d'une autre
    /// version (ou une base vide) est refusé avec l'invitation à lancer `nephila build`.
    pub fn open_existing(repo: &Path) -> Result<Store> {
        ensure_no_symlink(repo)?;
        let path = db_path(repo);
        if !path.is_file() {
            return Err(Error::Message(format!(
                "aucun graphe dans {} : lancez `nephila build`",
                repo.display()
            )));
        }
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_err)?;
        distrust_file(&conn)?;
        configure_write(&conn)?;
        let mut store = Store::new(conn, false);
        match store.user_version()? {
            v if v == SCHEMA_VERSION => {}
            SCHEMA_WITHOUT_REV
            | SCHEMA_WITH_REF_CONTEXT
            | SCHEMA_WITH_FILE_CONTEXTS
            | SCHEMA_WITHOUT_COMMUNITIES
            | SCHEMA_WITHOUT_ENRICH_LANGUAGE
            | SCHEMA_WITHOUT_ENRICH_CALLS
            | SCHEMA_WITHOUT_DECLARATION_DOC
            | SCHEMA_WITHOUT_USED_AT
            | SCHEMA_WITHOUT_SUBSYSTEMS
            | SCHEMA_WITHOUT_SERVED_MODEL
            | SCHEMA_WITHOUT_TEXT_INDEX
            | SCHEMA_WITHOUT_NODES_HASH => store.migrate_to_current()?,
            v => {
                return Err(Error::Message(format!(
                    "graphe de schéma {v} incompatible (attendu {SCHEMA_VERSION}) dans {} : lancez `nephila build`",
                    path.display()
                )))
            }
        }
        store.finish_write_opening()?;
        Ok(store)
    }

    /// Fin commune des ouvertures en écriture, une fois le schéma à jour. Les déclencheurs du
    /// fichier étant coupés, ceux de la recherche plein texte sont posés en `TEMP`, depuis le code,
    /// sur cette seule connexion (DEC-233).
    fn finish_write_opening(&mut self) -> Result<()> {
        // La table `nodes_fts`, avant le premier déclencheur, est déjà dans le fichier.
        let triggers = NODES_FTS_DDL
            .split("CREATE TRIGGER")
            .skip(1)
            .map(|body| format!("CREATE TEMP TRIGGER{body}"))
            .collect::<String>();
        self.conn.execute_batch(&triggers).map_err(db_err)?;
        self.load_resolution_marker()?;
        self.load_enrich_redact()
    }

    /// Ouvre le graphe en lecture seule, sans rien créer, dans une transaction de lecture qui
    /// dure autant que le `Store` (REQ-085).
    pub fn open_readonly(repo: &Path) -> Result<Store> {
        ensure_no_symlink(repo)?;
        let path = db_path(repo);
        if !path.is_file() {
            return Err(Error::Message(format!(
                "aucun graphe dans {} : lancez `nephila build`",
                repo.display()
            )));
        }
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(db_err)?;
        distrust_file(&conn)?;
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(db_err)?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(db_err)?;
        conn.set_prepared_statement_cache_capacity(STATEMENT_CACHE_CAPACITY);
        // Instantané de lecture pour toute la vie du `Store` (DEC-094) : la première lecture le
        // fixe, avant celle de la version du schéma ; la fermeture de la connexion y met fin.
        conn.execute_batch("BEGIN DEFERRED").map_err(db_err)?;
        conn.query_row("SELECT count(*) FROM sqlite_schema", [], |r| {
            r.get::<_, i64>(0)
        })
        .map_err(db_err)?;
        let mut store = Store::new(conn, true);
        match store.user_version()? {
            0 => {
                return Err(Error::Message(format!(
                    "graphe vide ou illisible dans {} : lancez `nephila build`",
                    path.display()
                )))
            }
            v if v == SCHEMA_VERSION
                || v == SCHEMA_WITHOUT_REV
                || v == SCHEMA_WITH_REF_CONTEXT
                || v == SCHEMA_WITH_FILE_CONTEXTS
                || v == SCHEMA_WITHOUT_COMMUNITIES
                || v == SCHEMA_WITHOUT_ENRICH_LANGUAGE
                || v == SCHEMA_WITHOUT_ENRICH_CALLS
                || v == SCHEMA_WITHOUT_DECLARATION_DOC
                || v == SCHEMA_WITHOUT_USED_AT
                || v == SCHEMA_WITHOUT_SUBSYSTEMS
                || v == SCHEMA_WITHOUT_SERVED_MODEL
                || v == SCHEMA_WITHOUT_TEXT_INDEX
                || v == SCHEMA_WITHOUT_NODES_HASH =>
            {
                store.version = v
            }
            v => return Err(version_error(v)),
        }
        store.load_enrich_redact()?;
        Ok(store)
    }

    /// Vrai pour un `Store` en lecture seule dont la transaction de lecture ouverte par
    /// `open_readonly` est toujours en cours (DEC-094).
    pub fn in_read_snapshot(&self) -> bool {
        self.read_only && !self.conn.is_autocommit()
    }

    /// Version du schéma du graphe ouvert (5 à 15 en lecture seule seulement : DEC-066, DEC-073,
    /// DEC-076).
    pub fn opened_schema_version(&self) -> i32 {
        self.version
    }

    /// Migre un schéma 5 à 16 en schéma 17 sur place : 5 -> 6, 6 -> 7, 7 -> 8, 8 -> 9, 9 -> 10, 10 -> 11, 11 -> 12, 12 -> 13, 13 -> 14, 14 -> 15, 15 -> 16, puis 16 -> 17,
    /// chacune en une seule transaction. Rien n'est perdu.
    fn migrate_to_current(&self) -> Result<()> {
        let from = self.user_version()?;
        let started = std::time::Instant::now();
        if from == SCHEMA_WITHOUT_REV {
            self.migrate_5_to_6()?;
        }
        self.migrate_6_to_7()?;
        self.migrate_7_to_8()?;
        self.migrate_8_to_9()?;
        self.migrate_9_to_10()?;
        self.migrate_10_to_11()?;
        self.migrate_11_to_12()?;
        self.migrate_12_to_13()?;
        self.migrate_13_to_14()?;
        self.migrate_14_to_15()?;
        self.migrate_15_to_16()?;
        self.migrate_16_to_17()?;
        // REQ-115 : écrite après la réussite, avec la version lue à l'ouverture.
        crate::trace!(
            "schéma: migration {from} vers {SCHEMA_VERSION} en {} ms",
            started.elapsed().as_millis()
        );
        Ok(())
    }

    /// Migre un schéma 8 en schéma 9 en une transaction `IMMEDIATE` (DEC-120) : création des deux
    /// tables des communautés (sans `IF NOT EXISTS` : un objet en conflit annule la migration),
    /// marqueur `à résoudre`, versions.
    fn migrate_8_to_9(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_COMMUNITIES {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "CREATE TABLE communities (
                 id       INTEGER PRIMARY KEY,
                 label    TEXT NOT NULL,
                 pivot    TEXT NOT NULL,
                 size     INTEGER NOT NULL,
                 cohesion REAL NOT NULL
             );
             {NODE_COMMUNITIES_DDL}
             INSERT OR REPLACE INTO meta(key, value) VALUES ('resolution', '{RESOLUTION_PENDING}');
             UPDATE meta SET value = '{SCHEMA_WITHOUT_ENRICH_LANGUAGE}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_ENRICH_LANGUAGE};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 9 en schéma 10 en une transaction `IMMEDIATE` (DEC-138) : colonne
    /// `enrichments.language` (vide pour les entrées existantes, sans `IF NOT EXISTS` : une
    /// colonne en conflit annule la migration), versions. Aucun marqueur `à résoudre`.
    fn migrate_9_to_10(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "ALTER TABLE enrichments ADD COLUMN language TEXT NOT NULL DEFAULT '';
             UPDATE meta SET value = '{SCHEMA_WITHOUT_ENRICH_CALLS}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_ENRICH_CALLS};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 10 en schéma 11 en une transaction `IMMEDIATE` (DEC-173) : table
    /// `enrich_calls` (sans `IF NOT EXISTS` : un objet en conflit annule la migration), versions.
    /// Aucun marqueur `à résoudre` : le graphe n'a pas changé.
    fn migrate_10_to_11(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_ENRICH_CALLS {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "{ENRICH_CALLS_DDL}
             UPDATE meta SET value = '{SCHEMA_WITHOUT_DECLARATION_DOC}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_DECLARATION_DOC};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 11 en schéma 12 en une transaction `IMMEDIATE` (DEC-180) : colonne
    /// `declarations.doc` (NULL pour les déclarations existantes, sans `IF NOT EXISTS` : une
    /// colonne en conflit annule la migration), versions. Aucun marqueur `à résoudre`.
    fn migrate_11_to_12(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_DECLARATION_DOC {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "ALTER TABLE declarations ADD COLUMN doc TEXT;
             UPDATE meta SET value = '{SCHEMA_WITHOUT_USED_AT}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_USED_AT};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 12 en schéma 13 en une transaction `IMMEDIATE` (DEC-190) : table
    /// `enrichments` recréée (clé complète, colonne `used_at`), lignes copiées avec `used_at` = 0,
    /// versions.
    fn migrate_12_to_13(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_USED_AT {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "ALTER TABLE enrichments RENAME TO enrichments_old;
             {ENRICHMENTS_DDL_13}
             INSERT INTO enrichments(path, content_hash, model, prompt_version, payload, language, used_at)
                 SELECT path, content_hash, model, prompt_version, payload, language, 0 FROM enrichments_old;
             DROP TABLE enrichments_old;
             UPDATE meta SET value = '{SCHEMA_WITHOUT_SUBSYSTEMS}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_SUBSYSTEMS};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 13 en schéma 14 en une transaction `IMMEDIATE` (DEC-196) : colonne
    /// `communities.description`, table `subsystem_names` (sans `IF NOT EXISTS` : un objet en
    /// conflit annule la migration), versions.
    fn migrate_13_to_14(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_SUBSYSTEMS {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "ALTER TABLE communities ADD COLUMN description TEXT;
             {SUBSYSTEM_NAMES_DDL}
             UPDATE meta SET value = '{SCHEMA_WITHOUT_SERVED_MODEL}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_SERVED_MODEL};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 14 en schéma 15 en une transaction `IMMEDIATE` (DEC-208) : colonne
    /// `enrichments.served_model` (vide pour les entrées existantes), versions.
    fn migrate_14_to_15(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_SERVED_MODEL {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "ALTER TABLE enrichments ADD COLUMN served_model TEXT;
             UPDATE meta SET value = '{SCHEMA_WITHOUT_TEXT_INDEX}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_TEXT_INDEX};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 15 en schéma 16 en une transaction `IMMEDIATE` (DEC-217) : table plein
    /// texte et déclencheurs, `rebuild` depuis les nœuds existants, versions. Sans marqueur
    /// `à résoudre` ni appel LLM.
    fn migrate_15_to_16(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_TEXT_INDEX {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "{NODES_FTS_DDL}
             INSERT INTO nodes_fts(nodes_fts) VALUES('rebuild');
             UPDATE meta SET value = '{SCHEMA_WITHOUT_NODES_HASH}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_NODES_HASH};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 16 en schéma 17 en une transaction `IMMEDIATE` (DEC-222) : colonne
    /// `enrichments.nodes_hash`, puis, pour chaque entrée, l'empreinte de la liste triée des
    /// identifiants de ses résumés (charge illisible ou trop récente : liste vide). Sans appel LLM.
    fn migrate_16_to_17(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_NODES_HASH {
            return Ok(());
        }
        tx.execute_batch("ALTER TABLE enrichments ADD COLUMN nodes_hash TEXT;")
            .map_err(db_err)?;
        let entries: Vec<(i64, String)> = {
            let mut st = tx
                .prepare("SELECT rowid, payload FROM enrichments")
                .map_err(db_err)?;
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db_err)?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(db_err)?
        };
        {
            let mut up = tx
                .prepare("UPDATE enrichments SET nodes_hash = ?2 WHERE rowid = ?1")
                .map_err(db_err)?;
            for (rowid, json) in entries {
                let mut ids: Vec<String> = match serde_json::from_str::<Payload>(&json) {
                    Ok(p) if p.v <= PAYLOAD_VERSION => {
                        p.summaries.into_iter().map(|(id, _)| id).collect()
                    }
                    _ => Vec::new(),
                };
                ids.sort();
                up.execute(params![rowid, nodes_hash_of(&ids)])
                    .map_err(db_err)?;
            }
        }
        tx.execute_batch(&format!(
            "UPDATE meta SET value = '{SCHEMA_VERSION}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_VERSION};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 7 en schéma 8 en une transaction `IMMEDIATE` (DEC-076) : colonnes et index
    /// de `refs`, clé et tête de chaque référence existante (calculées par nephila), marqueur
    /// `à résoudre`, versions. Sans `IF NOT EXISTS` : un objet en conflit fait échouer la
    /// migration, qui est alors annulée en entier.
    fn migrate_7_to_8(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITH_FILE_CONTEXTS {
            return Ok(());
        }
        tx.execute_batch(
            "ALTER TABLE refs ADD COLUMN target_key TEXT NOT NULL DEFAULT '';
             ALTER TABLE refs ADD COLUMN target_head TEXT;
             ALTER TABLE refs ADD COLUMN unresolved INTEGER NOT NULL DEFAULT 0;",
        )
        .map_err(db_err)?;
        let rows: Vec<(i64, String)> = {
            let mut st = tx
                .prepare_cached("SELECT id, target_name FROM refs")
                .map_err(db_err)?;
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db_err)?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(db_err)?
        };
        {
            let mut up = tx
                .prepare_cached("UPDATE refs SET target_key = ?2, target_head = ?3 WHERE id = ?1")
                .map_err(db_err)?;
            for (id, name) in rows {
                let (key, head) = crate::resolve::name_keys(&name);
                up.execute(params![id, key, head]).map_err(db_err)?;
            }
        }
        tx.execute_batch(&format!(
            "CREATE INDEX idx_refs_key ON refs(target_key);
             CREATE INDEX idx_refs_head ON refs(target_head) WHERE target_head IS NOT NULL;
             CREATE INDEX idx_refs_unresolved ON refs(unresolved) WHERE unresolved = 1;
             INSERT OR REPLACE INTO meta(key, value) VALUES ('resolution', '{RESOLUTION_PENDING}');
             UPDATE meta SET value = '{SCHEMA_WITHOUT_COMMUNITIES}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITHOUT_COMMUNITIES};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 6 en schéma 7 en une transaction `IMMEDIATE` (DEC-073) : `refs` reconstruite
    /// avec les mêmes identifiants dans le même ordre, contextes reportés dans `file_contexts`,
    /// index supprimés et créés, versions. Sans `IF NOT EXISTS` : un objet en conflit fait
    /// échouer la migration, qui est alors annulée en entier.
    fn migrate_6_to_7(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITH_REF_CONTEXT {
            return Ok(());
        }
        tx.execute_batch(&format!(
            "CREATE TABLE file_contexts (
                 file    TEXT PRIMARY KEY REFERENCES files(path) ON DELETE CASCADE,
                 context TEXT NOT NULL
             );
             INSERT INTO file_contexts(file, context)
                 SELECT file, context FROM (
                     SELECT file, context, min(id) FROM refs
                     WHERE origin = 'parse' AND context IS NOT NULL GROUP BY file);
             CREATE TABLE refs_v7 (
                 id          INTEGER PRIMARY KEY,
                 source      TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
                 file        TEXT NOT NULL REFERENCES files(path) ON DELETE CASCADE,
                 kind        TEXT NOT NULL,
                 target_name TEXT NOT NULL,
                 origin      TEXT NOT NULL DEFAULT 'parse' CHECK (origin IN ('parse', 'llm'))
             );
             INSERT INTO refs_v7(id, source, file, kind, target_name, origin)
                 SELECT id, source, file, kind, target_name, origin FROM refs ORDER BY id;
             DROP TABLE refs;
             ALTER TABLE refs_v7 RENAME TO refs;
             CREATE INDEX idx_refs_source ON refs(source);
             CREATE INDEX idx_refs_file ON refs(file);
             DELETE FROM sqlite_sequence WHERE name = 'refs';
             DROP INDEX idx_edges_source;
             DROP INDEX idx_declarations_node;
             CREATE INDEX idx_declarations_node_file ON declarations(node, file);
             UPDATE meta SET value = '{SCHEMA_WITH_FILE_CONTEXTS}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITH_FILE_CONTEXTS};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    /// Migre un schéma 5 en schéma 6 sur place, en une seule transaction : colonne, remplissage
    /// (inverse calculé en Rust), index, `meta.schema_version`, `user_version`. Rien n'est perdu.
    fn migrate_5_to_6(&self) -> Result<()> {
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )
        .map_err(db_err)?;
        // Un autre processus a pu migrer entre la lecture de la version et le verrou.
        if self.user_version()? != SCHEMA_WITHOUT_REV {
            return Ok(());
        }
        tx.execute_batch("ALTER TABLE nodes ADD COLUMN qualified_rev TEXT NOT NULL DEFAULT ''")
            .map_err(db_err)?;
        let rows: Vec<(String, String)> = {
            let mut st = tx
                .prepare_cached("SELECT id, qualified FROM nodes")
                .map_err(db_err)?;
            let rows = st
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db_err)?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(db_err)?
        };
        {
            let mut up = tx
                .prepare_cached("UPDATE nodes SET qualified_rev = ?2 WHERE id = ?1")
                .map_err(db_err)?;
            for (id, q) in rows {
                up.execute(params![id, reverse_qualified(&q)])
                    .map_err(db_err)?;
            }
        }
        tx.execute_batch(&format!(
            "CREATE INDEX idx_nodes_qualified_rev ON nodes(qualified_rev);
             UPDATE meta SET value = '{SCHEMA_WITH_REF_CONTEXT}' WHERE key = 'schema_version';
             PRAGMA user_version = {SCHEMA_WITH_REF_CONTEXT};"
        ))
        .map_err(db_err)?;
        commit_counted(tx)
    }

    fn user_version(&self) -> Result<i32> {
        self.conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .map_err(db_err)
    }

    /// Supprime toutes les tables de l'ancien schéma puis crée le schéma courant.
    fn recreate_schema(&self) -> Result<()> {
        let names: Vec<String> = {
            let mut st = self
                .conn
                .prepare_cached("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
                .map_err(db_err)?;
            let rows = st.query_map([], |r| r.get(0)).map_err(db_err)?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(db_err)?
        };
        let mut sql = String::from("PRAGMA foreign_keys = OFF;\nBEGIN;\n");
        // Les tables `nodes_fts_*` partent avec la table virtuelle `nodes_fts`, qui se supprime
        // la première (DEC-217).
        if names.iter().any(|n| n == "nodes_fts") {
            sql.push_str("DROP TABLE nodes_fts;\n");
        }
        for n in names.into_iter().filter(|n| !n.starts_with("nodes_fts")) {
            sql.push_str(&format!(
                "DROP TABLE IF EXISTS \"{}\";\n",
                n.replace('"', "\"\"")
            ));
        }
        sql.push_str("COMMIT;\nPRAGMA foreign_keys = ON;");
        self.conn.execute_batch(&sql).map_err(db_err)?;
        self.create_schema()
    }

    fn create_schema(&self) -> Result<()> {
        // Schéma et version dans une seule transaction : jamais de base à moitié créée.
        let sql = format!(
            "BEGIN;\n{SCHEMA}\nINSERT INTO meta(key, value) VALUES ('schema_version', '{SCHEMA_VERSION}'), ('resolution', '{RESOLUTION_PENDING}');\nPRAGMA user_version = {SCHEMA_VERSION};\nCOMMIT;"
        );
        self.conn.execute_batch(&sql).map_err(db_err)
    }

    fn ensure_writable(&self) -> Result<()> {
        if self.read_only {
            Err(Error::Message("graphe ouvert en lecture seule".to_string()))
        } else {
            Ok(())
        }
    }

    /// Vide entièrement le graphe (fichiers, nœuds, références, liens, résumé, meta sauf version).
    pub fn reset(&mut self) -> Result<()> {
        self.ensure_writable()?;
        self.end_fresh();
        let tx = self.conn.transaction().map_err(db_err)?;
        tx.execute_batch(
            "DELETE FROM edges; DELETE FROM file_contexts; DELETE FROM refs; DELETE FROM declarations; DELETE FROM nodes; DELETE FROM files;
             DELETE FROM node_communities; DELETE FROM communities; DELETE FROM summary; DELETE FROM meta WHERE key NOT IN ('schema_version', 'enrich_model', 'enrich_model_aliases', 'enrich_language', 'enrich_code', 'enrich_redact', 'enrich_scope', 'enrich_batches');",
        )
        .map_err(db_err)?;
        set_resolution_tx(&tx, RESOLUTION_PENDING)?;
        commit_counted(tx)?;
        self.stale = true;
        self.log = None;
        Ok(())
    }

    /// Vide le graphe et enregistre `files` « en attente » en une seule transaction : le graphe
    /// précédent n'est remplacé que si l'ensemble réussit.
    pub fn reset_with_pending_files(&mut self, files: &[FileRecord]) -> Result<()> {
        self.ensure_writable()?;
        self.end_fresh();
        let tx = self.conn.transaction().map_err(db_err)?;
        tx.execute_batch(
            "DELETE FROM edges; DELETE FROM file_contexts; DELETE FROM refs; DELETE FROM declarations; DELETE FROM nodes; DELETE FROM files;
             DELETE FROM node_communities; DELETE FROM communities; DELETE FROM summary; DELETE FROM meta WHERE key NOT IN ('schema_version', 'enrich_model', 'enrich_model_aliases', 'enrich_language', 'enrich_code', 'enrich_redact', 'enrich_scope', 'enrich_batches');",
        )
        .map_err(db_err)?;
        set_resolution_tx(&tx, RESOLUTION_PENDING)?;
        {
            let mut st = tx
                .prepare_cached("INSERT INTO files(path, hash, size, mtime, recorded_at, state) VALUES (?1, ?2, ?3, ?4, ?5, 'pending')")
                .map_err(db_err)?;
            for f in files {
                let size = i64::try_from(f.size)
                    .map_err(|_| Error::Message(format!("taille invalide pour {}", f.path)))?;
                st.execute(params![f.path, f.hash, size, f.mtime, now_ms()])
                    .map_err(db_err)?;
            }
        }
        commit_counted(tx)?;
        self.stale = true;
        self.log = None;
        self.fresh = true;
        Ok(())
    }

    /// Enregistre ou met à jour des fichiers (état d'origine conservé dans chaque enregistrement),
    /// en une seule transaction. Un fichier déjà connu garde ses nœuds.
    pub fn insert_files(&mut self, files: &[FileRecord]) -> Result<()> {
        self.ensure_writable()?;
        self.end_fresh();
        let tx = self.conn.transaction().map_err(db_err)?;
        {
            let mut st = tx
                .prepare_cached(
                    "INSERT INTO files(path, hash, size, mtime, recorded_at, state) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                     ON CONFLICT(path) DO UPDATE SET hash = excluded.hash, size = excluded.size,
                         mtime = excluded.mtime, recorded_at = excluded.recorded_at,
                         state = excluded.state",
                )
                .map_err(db_err)?;
            for f in files {
                let size = i64::try_from(f.size)
                    .map_err(|_| Error::Message(format!("taille invalide pour {}", f.path)))?;
                st.execute(params![
                    f.path,
                    f.hash,
                    size,
                    f.mtime,
                    now_ms(),
                    f.state.as_str()
                ])
                .map_err(db_err)?;
            }
        }
        commit_counted(tx)
    }

    /// Insère des fichiers à l'état « en attente ».
    pub fn insert_pending_files(&mut self, files: &[FileRecord]) -> Result<()> {
        let pending: Vec<FileRecord> = files
            .iter()
            .cloned()
            .map(|mut f| {
                f.state = FileState::Pending;
                f
            })
            .collect();
        self.insert_files(&pending)
    }

    /// Alias de `replace_structure`.
    pub fn replace_file(&mut self, path: &str, nodes: &[Node], refs: &[Ref]) -> Result<()> {
        self.replace_structure(path, nodes, refs)
    }

    /// Remplace en une transaction tout ce qui vient d'un fichier (déclarations et références,
    /// origines `parse` et `llm`), efface les résumés de ses nœuds, puis marque le fichier indexé.
    /// L'enrichissement conservé de même empreinte de contenu est réappliqué dans la même
    /// transaction, un enrichissement de contenu différent est supprimé (DEC-062). Le fichier doit être connu. Un nœud peut être déclaré
    /// par plusieurs fichiers (DEC-014) : la ligne du nœud (attributs, fichier de rattachement)
    /// est une projection des déclarations (DEC-026 : attributs et fichier de la déclaration de plus petit chemin, résumé de la plus petite déclaration résumée), les références restent attachées au fichier qui les a
    /// émises. Un nœud sans fichier (concept) est déclaré lui aussi par le fichier
    /// qui le mentionne et disparaît avec son dernier déclarant. Les nœuds `dependency` sont
    /// dérivés par la résolution (DEC-020) : ils ne sont jamais supprimés ici, seul
    /// `replace_derived_dependencies` les nettoie. Les références dont la source
    /// n'est pas déclarée par le fichier sont rejetées. Déclarations et références nouvelles
    /// ont l'origine `parse`.
    pub fn replace_structure(&mut self, path: &str, nodes: &[Node], refs: &[Ref]) -> Result<()> {
        let one = [(path.to_string(), nodes.to_vec(), refs.to_vec())];
        self.replace_structures(&one)
    }

    /// Comme `replace_structure` pour plusieurs fichiers en une seule transaction (tout ou rien) :
    /// évite une validation par fichier lors d'un build de milliers de fichiers.
    pub fn replace_structures(&mut self, items: &[(String, Vec<Node>, Vec<Ref>)]) -> Result<()> {
        self.replace_structures_counted(items).map(|_| ())
    }

    /// Comme `replace_structures` ; renvoie le nombre de fichiers dont l'enrichissement conservé
    /// a été réappliqué (DEC-062). Prépare (DEC-086) puis écrit ; une erreur de préparation est
    /// rendue à son rang, après le contrôle « fichier connu » des fichiers qui la précèdent.
    pub fn replace_structures_counted(
        &mut self,
        items: &[(String, Vec<Node>, Vec<Ref>)],
    ) -> Result<usize> {
        let prepared: Vec<(&str, Result<PreparedStructure>)> = items
            .iter()
            .map(|(p, n, r)| (p.as_str(), prepare_raw(p, n, r)))
            .collect();
        self.write_items(prepared).map(|w| w.reapplied)
    }

    /// Écrit des structures préparées (DEC-086) en une seule transaction, tout ou rien : que des
    /// instructions SQL, aucun calcul. Renvoie le nombre de fichiers dont l'enrichissement
    /// conservé a été réappliqué (DEC-062) et celui des entrées conservées illisibles écartées
    /// (DEC-114).
    pub fn write_prepared(&mut self, items: &[PreparedStructure]) -> Result<WrittenStructures> {
        self.write_items(items.iter().map(|p| (p.path.as_str(), Ok(p))))
    }

    fn write_items<'a, B: Borrow<PreparedStructure>>(
        &mut self,
        items: impl IntoIterator<Item = (&'a str, Result<B>)>,
    ) -> Result<WrittenStructures> {
        self.ensure_writable()?;
        let tx = self.conn.transaction().map_err(db_err)?;
        let mut written = WrittenStructures::default();
        let mut newly: std::collections::HashSet<&str> = std::collections::HashSet::new();
        let mut any = false;
        let track = self.log.is_some();
        let mut pending = ChangeLog::default();
        for (path, item) in items {
            if !any {
                mark_stale_tx(self.stale, &tx)?;
                any = true;
            }
            require_known(&tx, path)?;
            let p = item?;
            let p: &PreparedStructure = p.borrow();
            let fresh = self.fresh && !self.written.contains(path) && !newly.contains(path);
            if fresh {
                written.add(write_structure_fresh(
                    &tx,
                    p,
                    &self.orphans,
                    &self.prompt_versions,
                )?);
                newly.insert(path);
                continue;
            }
            let mut touched = Touched::new(track);
            clear_summaries(&tx, path, &mut touched)?;
            release_file(&tx, path, None, &mut touched)?;
            insert_nodes(&tx, path, &p.nodes, "parse", &mut touched)?;
            insert_prepared_refs(&tx, p, &mut touched)?;
            tx.prepare_cached("UPDATE files SET state = 'indexed' WHERE path = ?1")
                .map_err(db_err)?
                .execute([path])
                .map_err(db_err)?;
            written.add(reapply_enrichment(
                &tx,
                path,
                &self.orphans,
                &self.prompt_versions,
                &mut touched,
            )?);
            finish_file(&tx, path, &mut touched)?;
            pending.merge(touched.log);
        }
        commit_counted(tx)?;
        self.merge_log(pending);
        if any {
            self.stale = true;
        }
        if self.fresh {
            let done: Vec<String> = newly.iter().map(|p| (*p).to_string()).collect();
            self.written.extend(done);
        }
        Ok(written)
    }

    /// Applique en une transaction le résultat de l'enrichissement d'un fichier : remplace ses
    /// déclarations et références d'origine `llm` (nœuds concept compris) et les résumés de ses
    /// nœuds, puis enregistre l'enrichissement conservé du chemin (`hash` = empreinte du contenu,
    /// `model`, version du prompt de la famille du chemin, payload). `summaries` : couples (identifiant, texte), les
    /// identifiants devant être déclarés par le fichier. Les références `llm` doivent partir d'un
    /// nœud déclaré par le fichier.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_enrichment(
        &mut self,
        path: &str,
        hash: &str,
        model: &str,
        language: &str,
        summaries: &[(String, String)],
        concept_nodes: &[Node],
        refs: &[Ref],
    ) -> Result<()> {
        self.apply_enrichments(
            model,
            language,
            &[EnrichmentWrite {
                path: path.to_string(),
                hash: hash.to_string(),
                summaries: summaries.to_vec(),
                concepts: concept_nodes.to_vec(),
                refs: refs.to_vec(),
                served_model: None,
                call_keys: Vec::new(),
            }],
        )
    }

    /// Comme `apply_enrichment` pour plusieurs fichiers en une seule transaction, tout ou rien
    /// (DEC-074) : mêmes contrôles et même entrée d'enrichissement conservé par fichier.
    pub fn apply_enrichments(
        &mut self,
        model: &str,
        language: &str,
        items: &[EnrichmentWrite],
    ) -> Result<()> {
        self.apply_group(model, language, &[], items)
    }

    /// Écrit en une seule transaction les résultats d'appels conservés (`calls`, avant les
    /// fichiers) puis les fichiers complets (`items`), tout ou rien (REQ-226, DEC-173). Sans
    /// fichier complet, le graphe n'a pas changé : le marqueur `à résoudre` n'est pas posé.
    /// Rien n'est ouvert si les deux listes sont vides.
    pub fn apply_group(
        &mut self,
        model: &str,
        language: &str,
        calls: &[CallWrite],
        items: &[EnrichmentWrite],
    ) -> Result<()> {
        self.ensure_writable()?;
        self.end_fresh();
        if calls.is_empty() && items.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction().map_err(db_err)?;
        if !items.is_empty() {
            mark_stale_tx(self.stale, &tx)?;
        }
        for call in calls {
            write_call(&tx, call)?;
        }
        let track = self.log.is_some();
        let mut pending = ChangeLog::default();
        for item in items {
            pending.merge(write_enrichment(
                &tx,
                model,
                language,
                item,
                track,
                &self.prompt_versions,
            )?);
        }
        commit_counted(tx)?;
        self.merge_log(pending);
        if !items.is_empty() {
            self.stale = true;
        }
        Ok(())
    }

    /// Versions des prompts utilisées pour les clés et les entrées d'enrichissement.
    pub fn prompt_versions(&self) -> PromptVersions {
        self.prompt_versions
    }

    /// Résultats d'appels conservés, indexés par clé. Une ligne illisible ou d'un autre format
    /// que `v` = 1 est ignorée, sans erreur ni trace : l'appel sera simplement renvoyé.
    pub fn call_results(&self) -> Result<HashMap<String, Enrichment>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT call_key, payload FROM enrich_calls")
            .map_err(db_err)?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(db_err)?;
        let mut out = HashMap::new();
        for row in rows {
            let (key, json) = row.map_err(db_err)?;
            if let Ok(p) = serde_json::from_str::<CallPayload>(&json) {
                if p.v == CALL_PAYLOAD_VERSION {
                    out.insert(key, p.into_enrichment());
                }
            }
        }
        Ok(out)
    }

    /// Fichiers indexés à enrichir : dans la portée de l'enrichissement (documents, plus les
    /// fichiers de code si `meta.enrich_code`, REQ-050) et sans enrichissement conservé pour
    /// (chemin, empreinte, modèle effectif, version du prompt de la famille du chemin). Le modèle effectif est celui
    /// de `meta.enrich_model` (écrit par `build`/`update` LLM actif) ; absent, le modèle n'est
    /// pas comparé.
    pub fn files_to_enrich(&self) -> Result<Vec<FileRecord>> {
        let names = match self.enrich_model()? {
            Some(_) => Some(self.enrich_model_names()?),
            None => None,
        };
        let language = self.enrich_language()?;
        let code = self.enrich_code()?;
        let scope = self.enrich_scope()?;
        self.files_to_enrich_with(names.as_deref(), language.as_deref(), code, &scope, false)
    }

    /// Comme `files_to_enrich`, sur des réglages donnés au lieu de ceux de `meta` (REQ-184,
    /// DEC-148) : sans `model`, aucune entrée ne vaut et tous les fichiers de la portée sont
    /// rendus ; `language` absente n'est pas comparée ; `code` inclut les fichiers de code.
    pub fn files_to_enrich_for(
        &self,
        model: Option<&[String]>,
        language: Option<&str>,
        code: bool,
        scope: &EnrichScope,
    ) -> Result<Vec<FileRecord>> {
        self.files_to_enrich_with(model, language, code, scope, true)
    }

    /// Requête commune. `no_model_is_all` : un modèle absent écarte toute entrée (réglages
    /// donnés) ; sinon il n'est pas comparé (réglages de `meta`, AC-184-10).
    fn files_to_enrich_with(
        &self,
        model: Option<&[String]>,
        language: Option<&str>,
        code: bool,
        scope: &EnrichScope,
        no_model_is_all: bool,
    ) -> Result<Vec<FileRecord>> {
        let scope = scope.compile()?;
        // Un graphe lu en schéma 5 à 9 n'a pas la colonne : condition d'avant, sans la langue.
        let with_language = self.version >= SCHEMA_WITHOUT_ENRICH_CALLS;
        let all = no_model_is_all && model.is_none();
        // Noms équivalents du modèle effectif, en liste JSON (REQ-277) ; absente : non comparé.
        let model: Option<String> = model.map(names_json);
        let language_cond = if with_language {
            " AND (?2 IS NULL OR e.language = ?2)"
        } else {
            ""
        };
        // Schéma 17 : une entrée marquée (`nodes_hash` NULL, DEC-222) ne rend pas le fichier à jour.
        let marked_cond = if self.version >= SCHEMA_VERSION {
            " AND e.nodes_hash IS NOT NULL"
        } else {
            ""
        };
        let sql = if all {
            "SELECT f.path, NULL FROM files f WHERE f.state = 'indexed' ORDER BY f.path".to_string()
        } else {
            format!(
                "SELECT f.path, e.prompt_version FROM files f LEFT JOIN enrichments e
                 ON e.path = f.path AND e.content_hash = f.hash AND (?1 IS NULL OR e.model IN (SELECT value FROM json_each(?1))){language_cond}{marked_cond}
                 WHERE f.state = 'indexed' ORDER BY f.path"
            )
        };
        let mut st = self.conn.prepare_cached(&sql).map_err(db_err)?;
        let row = |r: &rusqlite::Row<'_>| Ok((r.get::<_, String>(0)?, r.get::<_, Option<u32>>(1)?));
        let rows: Vec<(String, Option<u32>)> = if all {
            st.query_map([], row)
        } else if with_language {
            st.query_map(params![model, language], row)
        } else {
            st.query_map(params![model], row)
        }
        .map_err(db_err)?
        .collect::<std::result::Result<_, _>>()
        .map_err(db_err)?;
        // Plusieurs entrées par chemin : le fichier est à enrichir si aucune n'a la version du prompt.
        let up_to_date: std::collections::HashSet<&str> = rows
            .iter()
            .filter(|(p, v)| !all && *v == Some(self.prompt_versions.of_path(p)))
            .map(|(p, _)| p.as_str())
            .collect();
        let set: std::collections::HashSet<String> = rows
            .iter()
            .filter(|(p, _)| !up_to_date.contains(p.as_str()))
            .map(|(p, _)| p.clone())
            .filter(|p| (code || crate::llm::enrich::is_markdown(p)) && scope.contains(p))
            .collect();
        Ok(self
            .files()?
            .into_iter()
            .filter(|f| set.contains(&f.path))
            .collect())
    }

    /// Nombre de fichiers de la portée déjà enrichis (contenu inchangé) avec un autre modèle que
    /// les noms `models` (équivalents, REQ-277) (REQ-196, DEC-159) ; la langue et la version du
    /// prompt ne sont pas comparées.
    pub fn count_enriched_with_other_model(
        &self,
        models: &[String],
        code: bool,
        scope: &EnrichScope,
    ) -> Result<usize> {
        let scope = scope.compile()?;
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT f.path FROM files f
                 WHERE f.state = 'indexed'
                 AND EXISTS (SELECT 1 FROM enrichments e
                             WHERE e.path = f.path AND e.content_hash = f.hash)
                 AND NOT EXISTS (SELECT 1 FROM enrichments e
                                 WHERE e.path = f.path AND e.content_hash = f.hash
                                   AND e.model IN (SELECT value FROM json_each(?1)))",
            )
            .map_err(db_err)?;
        let paths: Vec<String> = st
            .query_map(params![names_json(models)], |r| r.get::<_, String>(0))
            .map_err(db_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(db_err)?;
        let set: std::collections::HashSet<String> = paths
            .into_iter()
            .filter(|p| (code || crate::llm::enrich::is_markdown(p)) && scope.contains(p))
            .collect();
        Ok(set.len())
    }

    /// Fichiers indexés de la portée Markdown/code (REQ-050) que les motifs écartent (REQ-207).
    pub fn count_out_of_scope(&self, code: bool, scope: &EnrichScope) -> Result<usize> {
        let scope = scope.compile()?;
        Ok(self
            .files()?
            .iter()
            .filter(|f| f.state == FileState::Indexed)
            .filter(|f| code || crate::llm::enrich::is_markdown(&f.path))
            .filter(|f| !scope.contains(&f.path))
            .count())
    }

    /// Motifs de la portée enregistrés par le dernier `build`/`update` LLM actif ; clé absente
    /// ou illisible : liste par défaut (REQ-207, DEC-166).
    pub fn enrich_scope(&self) -> Result<EnrichScope> {
        match self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = 'enrich_scope'")
            .map_err(db_err)?
            .query_row([], |r| r.get::<_, String>(0))
        {
            Ok(v) => Ok(serde_json::from_str(&v).unwrap_or_default()),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(EnrichScope::default()),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Enregistre les motifs effectifs d'une commande LLM active.
    pub fn set_enrich_scope(&mut self, scope: &EnrichScope) -> Result<()> {
        self.ensure_writable()?;
        let json = serde_json::to_string(scope)
            .map_err(|e| Error::Message(format!("motifs de portée illisibles : {e}")))?;
        self.conn
            .prepare_cached(
                "INSERT INTO meta(key, value) VALUES ('enrich_scope', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .map_err(db_err)?
            .execute([json])
            .map_err(db_err)?;
        Ok(())
    }

    /// Lots du fournisseur en cours, enregistrés par `--batch` (REQ-215, DEC-168) ; clé absente
    /// ou illisible : aucun.
    pub fn enrich_batches(&self) -> Result<Vec<EnrichBatch>> {
        match self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = 'enrich_batches'")
            .map_err(db_err)?
            .query_row([], |r| r.get::<_, String>(0))
        {
            Ok(v) => Ok(serde_json::from_str(&v).unwrap_or_default()),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Vec::new()),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Remplace la liste des lots du fournisseur en cours ; une liste vide les oublie.
    pub fn set_enrich_batches(&mut self, batches: &[EnrichBatch]) -> Result<()> {
        self.ensure_writable()?;
        let json = serde_json::to_string(batches)
            .map_err(|e| Error::Message(format!("lots du fournisseur illisibles : {e}")))?;
        self.conn
            .prepare_cached(
                "INSERT INTO meta(key, value) VALUES ('enrich_batches', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .map_err(db_err)?
            .execute([json])
            .map_err(db_err)?;
        Ok(())
    }

    /// Nombre de fichiers à enrichir.
    pub fn count_files_to_enrich(&self) -> Result<usize> {
        Ok(self.files_to_enrich()?.len())
    }

    /// Portée enregistrée par le dernier `build`/`update` LLM actif (`false` : documents seuls).
    pub fn enrich_code(&self) -> Result<bool> {
        match self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = 'enrich_code'")
            .map_err(db_err)?
            .query_row([], |r| r.get::<_, String>(0))
        {
            Ok(v) => Ok(v == "true"),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(false),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Lit `meta.enrich_redact` (absent : vrai) et règle les versions effectives (REQ-265).
    fn load_enrich_redact(&mut self) -> Result<()> {
        let value = match self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = 'enrich_redact'")
            .map_err(db_err)?
            .query_row([], |r| r.get::<_, String>(0))
        {
            Ok(v) => v != "false",
            Err(rusqlite::Error::QueryReturnedNoRows) => true,
            Err(e) => return Err(db_err(e)),
        };
        self.use_enrich_redact(value);
        Ok(())
    }

    /// Règle le masquage pris en compte par les versions effectives, sans rien écrire
    /// (estimation `--dry-run`, REQ-265).
    pub fn use_enrich_redact(&mut self, redact: bool) {
        self.prompt_versions.masking_off = !redact;
    }

    /// Enregistre `enrich_redact` d'une commande LLM active et règle les versions effectives.
    pub fn set_enrich_redact(&mut self, redact: bool) -> Result<()> {
        self.ensure_writable()?;
        self.conn
            .prepare_cached(
                "INSERT INTO meta(key, value) VALUES ('enrich_redact', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .map_err(db_err)?
            .execute([if redact { "true" } else { "false" }])
            .map_err(db_err)?;
        self.use_enrich_redact(redact);
        Ok(())
    }

    /// Enregistre la portée effective d'une commande LLM active.
    pub fn set_enrich_code(&mut self, code: bool) -> Result<()> {
        self.ensure_writable()?;
        self.conn
            .prepare_cached(
                "INSERT INTO meta(key, value) VALUES ('enrich_code', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .map_err(db_err)?
            .execute([if code { "true" } else { "false" }])
            .map_err(db_err)?;
        Ok(())
    }

    /// Modèle effectif du dernier `build`/`update` LLM actif (`None` : aucun depuis la
    /// réinitialisation).
    pub fn enrich_model(&self) -> Result<Option<String>> {
        match self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = 'enrich_model'")
            .map_err(db_err)?
            .query_row([], |r| r.get::<_, String>(0))
        {
            Ok(m) => Ok(Some(m)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Noms tenus pour le même modèle que le modèle effectif (REQ-277) : la liste enregistrée,
    /// sinon le seul modèle effectif ; vide sans modèle.
    pub fn enrich_model_names(&self) -> Result<Vec<String>> {
        let listed: Option<String> = match self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = 'enrich_model_aliases'")
            .map_err(db_err)?
            .query_row([], |r| r.get(0))
        {
            Ok(v) => Some(v),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(db_err(e)),
        };
        if let Some(l) = listed {
            if let Ok(names) = serde_json::from_str::<Vec<String>>(&l) {
                return Ok(names);
            }
        }
        Ok(self.enrich_model()?.into_iter().collect())
    }

    /// Enregistre les noms équivalents au modèle effectif : la liste triée s'il y en a plus d'un,
    /// sinon la clé est retirée (REQ-277).
    pub fn set_enrich_model_names(&mut self, names: &[String]) -> Result<()> {
        self.ensure_writable()?;
        if names.len() > 1 {
            let mut sorted = names.to_vec();
            sorted.sort();
            self.conn
                .prepare_cached(
                    "INSERT INTO meta(key, value) VALUES ('enrich_model_aliases', ?1)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                )
                .map_err(db_err)?
                .execute([names_json(&sorted)])
                .map_err(db_err)?;
        } else {
            self.conn
                .execute("DELETE FROM meta WHERE key = 'enrich_model_aliases'", [])
                .map_err(db_err)?;
        }
        Ok(())
    }

    /// Langue des résumés du dernier `build`/`update` LLM actif (`None` : aucune depuis la
    /// réinitialisation ; elle n'est alors pas comparée, DEC-138).
    pub fn enrich_language(&self) -> Result<Option<String>> {
        match self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = 'enrich_language'")
            .map_err(db_err)?
            .query_row([], |r| r.get::<_, String>(0))
        {
            Ok(m) => Ok(Some(m)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Enregistre la langue des résumés d'une commande LLM active.
    pub fn set_enrich_language(&mut self, language: &str) -> Result<()> {
        self.ensure_writable()?;
        self.conn
            .prepare_cached(
                "INSERT INTO meta(key, value) VALUES ('enrich_language', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .map_err(db_err)?
            .execute([language])
            .map_err(db_err)?;
        Ok(())
    }

    /// Enregistre le modèle effectif d'une commande LLM active.
    pub fn set_enrich_model(&mut self, model: &str) -> Result<()> {
        self.ensure_writable()?;
        self.conn
            .prepare_cached(
                "INSERT INTO meta(key, value) VALUES ('enrich_model', ?1)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            )
            .map_err(db_err)?
            .execute([model])
            .map_err(db_err)?;
        Ok(())
    }

    /// Empreinte de contenu de l'enrichissement conservé d'un chemin (`None` : aucune entrée).
    pub fn enriched_hash(&self, path: &str) -> Result<Option<String>> {
        Ok(self.enrichment_entry(path)?.map(|e| e.content_hash))
    }

    /// Entrée d'enrichissement appliquée d'un chemin, sans son contenu : la dernière utilisée du
    /// contenu enregistré (chemin hors graphe : la plus récente du chemin, DEC-190).
    pub fn enrichment_entry(&self, path: &str) -> Result<Option<EnrichmentEntry>> {
        // Un graphe de schéma 12, lu seul, n'a qu'une entrée par chemin et pas de `used_at`.
        let order = if self.version >= SCHEMA_WITHOUT_SUBSYSTEMS {
            "e.used_at DESC, e.rowid DESC"
        } else {
            "e.rowid DESC"
        };
        match self
            .conn
            .prepare_cached(&format!(
                "SELECT e.content_hash, e.model, e.prompt_version, e.language FROM enrichments e
                 WHERE e.path = ?1
                 AND (e.content_hash = (SELECT hash FROM files WHERE path = ?1)
                      OR NOT EXISTS (SELECT 1 FROM files WHERE path = ?1))
                 ORDER BY {order}
                 LIMIT 1"
            ))
            .map_err(db_err)?
            .query_row([path], |r| {
                Ok(EnrichmentEntry {
                    content_hash: r.get(0)?,
                    model: r.get(1)?,
                    prompt_version: r.get(2)?,
                    language: r.get(3)?,
                })
            }) {
            Ok(e) => Ok(Some(e)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Chemins indexés qui ont, pour leur contenu enregistré, une entrée de la clé actuelle (modèle
    /// et langue enregistrés, version de la famille) qui n'est pas leur entrée appliquée (REQ-258).
    pub fn paths_with_unapplied_current_entry(&self) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare_cached(&format!(
                "SELECT e.path, e.prompt_version FROM enrichments e
                 JOIN files f ON f.path = e.path AND f.hash = e.content_hash
                 WHERE f.state = 'indexed'
                   AND e.model IN (SELECT value FROM json_each({NAMES_SQL}))
                   AND e.language IS (SELECT value FROM meta WHERE key = 'enrich_language')
                   AND EXISTS (SELECT 1 FROM enrichments o
                               WHERE o.path = e.path AND o.content_hash = e.content_hash
                                 AND (o.used_at > e.used_at
                                      OR (o.used_at = e.used_at AND o.rowid > e.rowid)))
                 ORDER BY e.path"
            ))
            .map_err(db_err)?;
        let rows: Vec<(String, u32)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .map_err(db_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(db_err)?;
        let mut paths: Vec<String> = rows
            .into_iter()
            .filter(|(p, v)| *v == self.prompt_versions.of_path(p))
            .map(|(p, _)| p)
            .collect();
        paths.dedup();
        Ok(paths)
    }

    /// Garde en mémoire les entrées d'enrichissement orphelines (chemin absent de `files`) :
    /// empreinte de contenu → chemins triés (REQ-257). À appeler juste avant l'analyse des fichiers.
    pub fn load_orphan_enrichments(&mut self) -> Result<()> {
        let mut map: Orphans = HashMap::new();
        let queries = [
            (
                "SELECT DISTINCT path, content_hash FROM enrichments
                 WHERE NOT EXISTS (SELECT 1 FROM files f WHERE f.path = enrichments.path)
                 ORDER BY path",
                false,
            ),
            (
                "SELECT DISTINCT e.path, e.content_hash FROM enrichments e
                 JOIN files f ON f.path = e.path AND f.hash = e.content_hash
                 WHERE e.content_hash IN (SELECT hash FROM files GROUP BY hash HAVING COUNT(*) > 1)
                 ORDER BY e.path",
                true,
            ),
        ];
        for (sql, indexed) in queries {
            let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
            let rows = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .map_err(db_err)?;
            for row in rows {
                let (path, hash) = row.map_err(db_err)?;
                map.entry(hash).or_default().push((path, indexed));
            }
        }
        self.orphans = map;
        Ok(())
    }

    /// Supprime les enrichissements conservés d'un chemin qui n'est plus connu du graphe, puis
    /// ceux de rang supérieur à 3 par chemin (`used_at` décroissant, DEC-190). Renvoie le nombre
    /// d'entrées supprimées.
    pub fn prune_enrichments(&mut self) -> Result<usize> {
        self.ensure_writable()?;
        self.end_fresh();
        // Les appels conservés d'un chemin disparu sont purgés sans être comptés (REQ-226).
        self.conn
            .execute(
                "DELETE FROM enrich_calls WHERE path NOT IN (SELECT path FROM files)",
                [],
            )
            .map_err(db_err)?;
        let absent = self
            .conn
            .prepare_cached(
                "DELETE FROM enrichments WHERE NOT EXISTS
                   (SELECT 1 FROM files f WHERE f.path = enrichments.path)",
            )
            .map_err(db_err)?
            .execute([])
            .map_err(db_err)?;
        let surplus = self
            .conn
            .prepare_cached(
                "DELETE FROM enrichments WHERE rowid IN (
                   SELECT rowid FROM (
                     SELECT rowid, ROW_NUMBER() OVER (
                       PARTITION BY path ORDER BY used_at DESC, rowid DESC) AS rank
                     FROM enrichments)
                   WHERE rank > 3)",
            )
            .map_err(db_err)?
            .execute([])
            .map_err(db_err)?;
        Ok(absent + surplus)
    }

    /// Supprime un fichier, ses nœuds, références et les liens attachés. Renvoie `false` si inconnu.
    pub fn remove_file(&mut self, path: &str) -> Result<bool> {
        Ok(self.remove_files(&[path])? > 0)
    }

    /// Supprime plusieurs fichiers (même effet que `remove_file` pour chacun) en une seule
    /// transaction, tout ou rien (DEC-074). Renvoie le nombre de fichiers qui existaient.
    pub fn remove_files(&mut self, paths: &[&str]) -> Result<usize> {
        self.ensure_writable()?;
        self.end_fresh();
        if paths.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction().map_err(db_err)?;
        mark_stale_tx(self.stale, &tx)?;
        let mut removed = 0;
        let track = self.log.is_some();
        let mut pending = ChangeLog::default();
        for path in paths {
            let mut touched = Touched::new(track);
            clear_summaries(&tx, path, &mut touched)?;
            release_file(&tx, path, None, &mut touched)?;
            finish_file(&tx, path, &mut touched)?;
            pending.merge(touched.log);
            removed += tx
                .prepare_cached("DELETE FROM files WHERE path = ?1")
                .map_err(db_err)?
                .execute([path])
                .map_err(db_err)?;
        }
        commit_counted(tx)?;
        self.merge_log(pending);
        self.stale = true;
        Ok(removed)
    }

    /// Remplace l'ensemble des liens dérivés (résolution, REQ-008).
    pub fn replace_edges(&mut self, edges: &[Edge]) -> Result<()> {
        self.ensure_writable()?;
        self.end_fresh();
        let tx = self.conn.transaction().map_err(db_err)?;
        replace_edges_tx(&tx, edges)?;
        commit_counted(tx)
    }

    pub fn nodes(&self) -> Result<Vec<Node>> {
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT id, kind, qualified, short, file, subkind, summary FROM nodes ORDER BY id",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, kind, qualified, short, file, subkind, summary) = row.map_err(db_err)?;
            out.push(Node {
                id,
                kind: NodeKind::parse(&kind)?,
                qualified,
                short,
                file,
                subkind: subkind.as_deref().map(SubKind::parse).transpose()?,
                summary,
            });
        }
        note_node_rows(out.len());
        Ok(out)
    }

    /// Parcourt les nœuds dans l'ordre de `nodes()`, un à la fois (DEC-092) : la mémoire ne
    /// dépend pas de la taille du graphe. Une erreur de `f` arrête le parcours et est rendue.
    pub fn for_each_node<E, F>(&self, mut f: F) -> std::result::Result<(), E>
    where
        E: From<Error>,
        F: FnMut(&Node) -> std::result::Result<(), E>,
    {
        self.for_each_node_with_community(|n, _| f(n))
    }

    /// Comme `for_each_node`, avec le numéro de communauté du nœud (jointure de `nodes` avec
    /// `node_communities`, REQ-149) ; `None` si les communautés ne sont pas calculées ou en
    /// dessous du schéma 9.
    pub fn for_each_node_with_community<E, F>(&self, mut f: F) -> std::result::Result<(), E>
    where
        E: From<Error>,
        F: FnMut(&Node, Option<i64>) -> std::result::Result<(), E>,
    {
        let sql = if self.version >= SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            "SELECT n.id, n.kind, n.qualified, n.short, n.file, n.subkind, n.summary, m.community \
             FROM nodes n LEFT JOIN node_communities m ON m.node = n.id ORDER BY n.id"
        } else {
            "SELECT id, kind, qualified, short, file, subkind, summary, NULL FROM nodes ORDER BY id"
        };
        let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
        let mut rows = st.query([]).map_err(db_err)?;
        while let Some(r) = rows.next().map_err(db_err)? {
            let kind: String = r.get(1).map_err(db_err)?;
            let subkind: Option<String> = r.get(5).map_err(db_err)?;
            let node = Node {
                id: r.get(0).map_err(db_err)?,
                kind: NodeKind::parse(&kind)?,
                qualified: r.get(2).map_err(db_err)?,
                short: r.get(3).map_err(db_err)?,
                file: r.get(4).map_err(db_err)?,
                subkind: subkind.as_deref().map(SubKind::parse).transpose()?,
                summary: r.get(6).map_err(db_err)?,
            };
            let community: Option<i64> = r.get(7).map_err(db_err)?;
            f(&node, community)?;
        }
        Ok(())
    }

    /// Nœuds susceptibles de correspondre à un nom saisi : identifiant, nom qualifié ou nom court
    /// égal à `name`, ou nom qualifié terminé par `name`. Triés par identifiant. L'appelant
    /// affine (frontière de segment).
    ///
    /// Schéma 6 : requêtes séparées sur index, réunies ici (DEC-066). Schéma 5 (lecture seule) :
    /// requête de la 0.18.0.
    pub fn nodes_matching(&self, name: &str) -> Result<Vec<Node>> {
        if self.version < SCHEMA_WITH_FILE_CONTEXTS {
            return self.run_resolve(RESOLVE_LEGACY, [name].as_slice());
        }
        let mut found = self.run_resolve(RESOLVE_ID, [name].as_slice())?;
        found.extend(self.run_resolve(RESOLVE_QUALIFIED, [name].as_slice())?);
        found.extend(self.run_resolve(RESOLVE_SHORT, [name].as_slice())?);
        let rev = reverse_qualified(name);
        for (c, next) in RESOLVE_BOUNDARIES {
            let lo = format!("{rev}{c}");
            let hi = format!("{rev}{next}");
            found.extend(self.run_resolve(RESOLVE_SUFFIX, [lo.as_str(), hi.as_str()].as_slice())?);
        }
        found.sort_by(|a, b| a.id.cmp(&b.id));
        found.dedup_by(|a, b| a.id == b.id);
        Ok(found)
    }

    pub(crate) fn run_resolve(&self, sql: &str, params: &[&str]) -> Result<Vec<Node>> {
        let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
        let rows = st
            .query_map(rusqlite::params_from_iter(params.iter()), |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, kind, qualified, short, file, subkind, summary) = row.map_err(db_err)?;
            out.push(Node {
                id,
                kind: NodeKind::parse(&kind)?,
                qualified,
                short,
                file,
                subkind: subkind.as_deref().map(SubKind::parse).transpose()?,
                summary,
            });
        }
        note_node_rows(out.len());
        Ok(out)
    }

    /// Nœud d'identifiant `id`.
    pub fn node_by_id(&self, id: &str) -> Result<Option<Node>> {
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT id, kind, qualified, short, file, subkind, summary FROM nodes WHERE id = ?1",
            )
            .map_err(db_err)?;
        let row = st.query_row([id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, Option<String>>(5)?,
                r.get::<_, Option<String>>(6)?,
            ))
        });
        match row {
            Ok((id, kind, qualified, short, file, subkind, summary)) => {
                note_node_rows(1);
                Ok(Some(Node {
                    id,
                    kind: NodeKind::parse(&kind)?,
                    qualified,
                    short,
                    file,
                    subkind: subkind.as_deref().map(SubKind::parse).transpose()?,
                    summary,
                }))
            }
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Liens sortants (`outgoing`) ou entrants du nœud `id`, sous la forme (autre extrémité,
    /// genre), triés par identifiant de l'autre extrémité puis genre.
    pub fn edges_at(&self, id: &str, outgoing: bool) -> Result<Vec<(String, EdgeKind)>> {
        let sql = if outgoing { EDGES_OUT } else { EDGES_IN };
        let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
        let rows = st
            .query_map([id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (other, kind) = row.map_err(db_err)?;
            out.push((other, EdgeKind::parse(&kind)?));
        }
        note_edge_rows(out.len());
        Ok(out)
    }

    pub fn count_edges(&self) -> Result<usize> {
        self.conn
            .prepare_cached(COUNT_EDGES)
            .map_err(db_err)?
            .query_row([], |r| r.get::<_, i64>(0))
            .map(|n| n as usize)
            .map_err(db_err)
    }

    pub fn count_nodes(&self) -> Result<usize> {
        self.count("nodes")
    }

    fn count(&self, table: &str) -> Result<usize> {
        self.conn
            .prepare_cached(&format!("SELECT COUNT(*) FROM {table}"))
            .map_err(db_err)?
            .query_row([], |r| r.get::<_, i64>(0))
            .map(|n| n as usize)
            .map_err(db_err)
    }

    pub fn edges(&self) -> Result<Vec<Edge>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT source, target, kind FROM edges ORDER BY source, target, kind")
            .map_err(db_err)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (source, target, kind) = row.map_err(db_err)?;
            out.push(Edge {
                source,
                target,
                kind: EdgeKind::parse(&kind)?,
            });
        }
        note_edge_rows(out.len());
        Ok(out)
    }

    /// Parcourt les liens dans l'ordre de `edges()`, un à la fois (DEC-092).
    pub fn for_each_edge<E, F>(&self, mut f: F) -> std::result::Result<(), E>
    where
        E: From<Error>,
        F: FnMut(&Edge) -> std::result::Result<(), E>,
    {
        let mut st = self
            .conn
            .prepare_cached("SELECT source, target, kind FROM edges ORDER BY source, target, kind")
            .map_err(db_err)?;
        let mut rows = st.query([]).map_err(db_err)?;
        while let Some(r) = rows.next().map_err(db_err)? {
            let kind: String = r.get(2).map_err(db_err)?;
            let edge = Edge {
                source: r.get(0).map_err(db_err)?,
                target: r.get(1).map_err(db_err)?,
                kind: EdgeKind::parse(&kind)?,
            };
            f(&edge)?;
        }
        Ok(())
    }

    /// Valeur de `meta.resolution`, `None` si la clé manque (schémas 5 à 7). Lecture seule.
    fn read_resolution_marker(&self) -> Result<Option<String>> {
        match self
            .conn
            .prepare_cached("SELECT value FROM meta WHERE key = 'resolution'")
            .map_err(db_err)?
            .query_row([], |r| r.get(0))
        {
            Ok(v) => Ok(Some(v)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Vrai si le graphe est de schéma 8 et marqué `à jour` (`meta.resolution`) : le statut
    /// `refs.unresolved` est alors celui d'une résolution terminée. Lecture seule (DEC-092).
    pub fn resolution_is_current(&self) -> Result<bool> {
        if self.version < SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            return Ok(false);
        }
        Ok(self.read_resolution_marker()?.as_deref() == Some(RESOLUTION_DONE))
    }

    /// Vrai si le graphe est « à résoudre » : `meta.resolution` différent de `à jour`, ou clé
    /// absente (REQ-088, DEC-097). Lecture seule, sans effet sur `graph.db`.
    pub fn needs_resolution(&self) -> Result<bool> {
        Ok(self.read_resolution_marker()?.as_deref() != Some(RESOLUTION_DONE))
    }

    /// Parcourt les références comptées non résolues (`refs.unresolved = 1`), dans l'ordre de
    /// `id`, sans copie de la table : `(source, genre, nom cible)`. À n'appeler que si
    /// `resolution_is_current()` (schéma 8).
    pub fn for_each_unresolved<E, F>(&self, mut f: F) -> std::result::Result<(), E>
    where
        E: From<Error>,
        F: FnMut(&str, EdgeKind, &str) -> std::result::Result<(), E>,
    {
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT source, kind, target_name FROM refs WHERE unresolved = 1 ORDER BY id",
            )
            .map_err(db_err)?;
        let mut rows = st.query([]).map_err(db_err)?;
        while let Some(r) = rows.next().map_err(db_err)? {
            let kind: String = r.get(1).map_err(db_err)?;
            let kind = EdgeKind::parse(&kind)?;
            let source = r
                .get_ref(0)
                .map_err(db_err)?
                .as_str()
                .map_err(|e| db_err(e.into()))?;
            let target = r
                .get_ref(2)
                .map_err(db_err)?
                .as_str()
                .map_err(|e| db_err(e.into()))?;
            f(source, kind, target)?;
        }
        Ok(())
    }

    pub fn refs(&self) -> Result<Vec<Ref>> {
        Ok(self
            .refs_with_origin()?
            .into_iter()
            .map(|(r, _)| r)
            .collect())
    }

    /// Références avec leur fichier et leur origine, dans l'ordre d'insertion, sans contexte.
    pub fn file_refs(&self) -> Result<Vec<FileRef>> {
        let mut st = self.conn.prepare_cached(FILE_REFS_SQL).map_err(db_err)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, source, kind, target_name, origin, file) = row.map_err(db_err)?;
            out.push(FileRef {
                id,
                r: Ref {
                    source,
                    kind: EdgeKind::parse(&kind)?,
                    target_name,
                    context: None,
                },
                origin: if origin == "llm" {
                    RefOrigin::Llm
                } else {
                    RefOrigin::Parse
                },
                file,
            });
        }
        Ok(out)
    }

    /// Contexte d'imports de chaque fichier qui en a un (`file_contexts` ; sur un schéma 5 ou 6
    /// en lecture seule, le contexte de ses références d'analyse).
    pub fn file_contexts(&self) -> Result<std::collections::HashMap<String, String>> {
        let sql = if self.version < SCHEMA_WITH_FILE_CONTEXTS {
            FILE_CONTEXTS_LEGACY_SQL
        } else {
            FILE_CONTEXTS_SQL
        };
        let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(db_err)?;
        rows.collect::<std::result::Result<_, _>>().map_err(db_err)
    }

    /// Références avec leur origine (`parse` ou `llm`), dans l'ordre d'insertion. Le contexte
    /// d'une référence d'analyse est celui de son fichier (`file_contexts`), une référence `llm`
    /// n'en a pas ; sur un schéma 5 ou 6 (lecture seule), il vient de `refs.context`.
    pub fn refs_with_origin(&self) -> Result<Vec<(Ref, RefOrigin)>> {
        let sql = if self.version < SCHEMA_WITH_FILE_CONTEXTS {
            REFS_LEGACY_SQL
        } else {
            REFS_SQL
        };
        let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (source, kind, target_name, context, origin) = row.map_err(db_err)?;
            let origin = if origin == "llm" {
                RefOrigin::Llm
            } else {
                RefOrigin::Parse
            };
            out.push((
                Ref {
                    source,
                    kind: EdgeKind::parse(&kind)?,
                    target_name,
                    context,
                },
                origin,
            ));
        }
        Ok(out)
    }

    /// Remplace les nœuds `dependency` dérivés par la résolution (sans déclaration, DEC-020) :
    /// ceux qui ne sont plus visés disparaissent, les autres sont créés ou conservés.
    pub fn replace_derived_dependencies(&mut self, deps: &[Node]) -> Result<()> {
        self.ensure_writable()?;
        self.end_fresh();
        let tx = self.conn.transaction().map_err(db_err)?;
        let changes = replace_dependencies_tx(&tx, deps)?;
        commit_counted(tx)?;
        self.merge_log(changes);
        Ok(())
    }

    /// Écrit en une seule transaction les dépendances dérivées, les liens et le résumé global
    /// d'une passe de résolution (DEC-074). `summary` calcule le résumé sur l'état que la
    /// transaction vient d'écrire (texte, horodatage). Une erreur annule toute la passe.
    ///
    /// Passe complète : le statut des références est remis à zéro (par l'index partiel) puis
    /// posé sur `unresolved` (identifiants de `refs`), et le marqueur passe à `à jour` (DEC-076).
    pub(crate) fn write_resolution<F>(
        &mut self,
        deps: &[Node],
        edges: &[Edge],
        unresolved: &[i64],
        summary: F,
    ) -> Result<std::time::Duration>
    where
        F: FnOnce(&Store, &ChangeLog) -> Result<PassSummary>,
    {
        self.ensure_writable()?;
        self.end_fresh();
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Deferred,
        )
        .map_err(db_err)?;
        let changes = replace_dependencies_tx(&tx, deps)?;
        replace_edges_tx(&tx, edges)?;
        tx.prepare_cached("UPDATE refs SET unresolved = 0 WHERE unresolved = 1")
            .map_err(db_err)?
            .execute([])
            .map_err(db_err)?;
        {
            let mut mark = tx
                .prepare_cached("UPDATE refs SET unresolved = 1 WHERE id = ?1")
                .map_err(db_err)?;
            for id in unresolved {
                mark.execute([id]).map_err(db_err)?;
            }
        }
        // Les lectures du calcul passent par la même connexion : elles voient la transaction.
        let done = summary(self, &changes)?;
        let written = write_pass_summary(&tx, &done)?;
        set_resolution_tx(&tx, RESOLUTION_DONE)?;
        commit_counted(tx)?;
        self.stale = false;
        // La passe remet le journal à vide ; ses nœuds `dependency` créés ou supprimés sont ce
        // que la passe suivante doit relire.
        self.log = Some(changes);
        Ok(written)
    }

    /// Nœuds de l'index de résolution : identifiant, genre, nom qualifié, nom court, fichier
    /// (chargement léger de la passe incrémentale, sans résumé ni ordre).
    pub(crate) fn resolution_nodes(&self) -> Result<Vec<Node>> {
        let mut st = self.conn.prepare_cached(RESOLVE_NODES).map_err(db_err)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, kind, qualified, short, file) = row.map_err(db_err)?;
            out.push(Node {
                id,
                kind: NodeKind::parse(&kind)?,
                qualified,
                short,
                file,
                subkind: None,
                summary: None,
            });
        }
        note_node_rows(out.len());
        Ok(out)
    }

    /// Premier champ texte de chaque ligne de `sql` pour le paramètre `arg`.
    fn strings_of(&self, sql: &str, arg: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
        let rows = st
            .query_map([arg], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        rows.collect::<std::result::Result<_, _>>().map_err(db_err)
    }

    /// Sources des références dont la clé (`by_head` faux) ou la tête (`by_head` vrai) vaut `key`.
    pub(crate) fn ref_sources_by_key(&self, key: &str, by_head: bool) -> Result<Vec<String>> {
        self.strings_of(
            if by_head {
                REF_SOURCES_BY_HEAD
            } else {
                REF_SOURCES_BY_KEY
            },
            key,
        )
    }

    /// Sources des références écrites par le fichier `file`.
    pub(crate) fn ref_sources_of_file(&self, file: &str) -> Result<Vec<String>> {
        self.strings_of(REF_SOURCES_BY_FILE, file)
    }

    /// Cibles des liens `depends_on` stockés d'une source qui sont des nœuds `dependency`
    /// (recherche des dépendances qui disparaissent, REQ-087).
    pub(crate) fn stored_dependencies(&self, source: &str) -> Result<Vec<String>> {
        let mut st = self.conn.prepare_cached(STORED_REF_EDGES).map_err(db_err)?;
        let rows = st
            .query_map([source], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        let prefix = format!("{}:", NodeKind::Dependency.as_str());
        let mut seen = 0;
        for row in rows {
            let (target, kind) = row.map_err(db_err)?;
            seen += 1;
            if kind == EdgeKind::DependsOn.as_str() && target.starts_with(&prefix) {
                out.push(target);
            }
        }
        note_edge_rows(seen);
        Ok(out)
    }

    /// Sources des liens `depends_on` stockés qui visent `target`.
    pub(crate) fn depends_on_sources(&self, target: &str) -> Result<Vec<String>> {
        let out = self.strings_of(DEPENDS_ON_SOURCES, target)?;
        note_edge_rows(out.len());
        Ok(out)
    }

    /// Fichiers qui déclarent le nœud `node`.
    pub(crate) fn declaring_files(&self, node: &str) -> Result<Vec<String>> {
        self.strings_of(DECLARING_FILES, node)
    }

    /// Nœuds déclarés par le fichier `file`.
    pub(crate) fn declared_nodes(&self, file: &str) -> Result<Vec<String>> {
        self.strings_of(DECLARED_NODES, file)
    }

    /// Contexte d'imports d'un fichier, s'il en a un.
    pub(crate) fn file_context(&self, file: &str) -> Result<Option<String>> {
        match self
            .conn
            .prepare_cached(FILE_CONTEXT)
            .map_err(db_err)?
            .query_row([file], |r| r.get::<_, String>(0))
        {
            Ok(c) => Ok(Some(c)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Références dont la source est `source`, dans l'ordre d'insertion, avec leur statut stocké
    /// (vrai : comptée non résolue).
    pub(crate) fn refs_of_source(&self, source: &str) -> Result<Vec<(FileRef, bool)>> {
        let mut st = self.conn.prepare_cached(REFS_OF_SOURCE).map_err(db_err)?;
        let rows = st
            .query_map([source], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, i64>(5)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, kind, target_name, origin, file, unresolved) = row.map_err(db_err)?;
            out.push((
                FileRef {
                    id,
                    r: Ref {
                        source: source.to_string(),
                        kind: EdgeKind::parse(&kind)?,
                        target_name,
                        context: None,
                    },
                    origin: if origin == "llm" {
                        RefOrigin::Llm
                    } else {
                        RefOrigin::Parse
                    },
                    file,
                },
                unresolved != 0,
            ));
        }
        Ok(out)
    }

    /// Écrit en une transaction une passe incrémentale (DEC-077 point 3) : dépendances dérivées
    /// manquantes, différence des liens de chaque source et des liens `contains` de chaque cible
    /// réévaluées, dépendances devenues inutiles, statut des références, résumé et marqueur.
    /// Le journal repart des seuls nœuds `dependency` créés ou supprimés par la passe.
    pub(crate) fn write_incremental<F>(
        &mut self,
        w: &IncrementalWrite,
        summary: F,
    ) -> Result<std::time::Duration>
    where
        F: FnOnce(&Store, &ChangeLog) -> Result<PassSummary>,
    {
        self.ensure_writable()?;
        self.end_fresh();
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Deferred,
        )
        .map_err(db_err)?;
        let mut log = ChangeLog::default();
        insert_derived_dependencies(&tx, &w.dependencies, &mut log)?;
        let candidates = diff_source_edges(&tx, &w.sources)?;
        diff_contains_edges(&tx, &w.contained)?;
        delete_unused_dependencies(&tx, &candidates, &mut log)?;
        {
            let mut set = tx.prepare_cached(SET_UNRESOLVED).map_err(db_err)?;
            for (id, unresolved) in &w.statuses {
                set.execute(params![id, i64::from(*unresolved)])
                    .map_err(db_err)?;
            }
        }
        // Les lectures du calcul passent par la même connexion : elles voient la transaction.
        let done = summary(self, &log)?;
        let written = write_pass_summary(&tx, &done)?;
        set_resolution_tx(&tx, RESOLUTION_DONE)?;
        commit_counted(tx)?;
        self.stale = false;
        self.log = Some(log);
        Ok(written)
    }

    /// Cibles des liens `depends_on` d'un module (résumé d'une passe incrémentale, DEC-078).
    pub(crate) fn module_dependencies(&self, module: &str) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare_cached(SUMMARY_DEPENDS_ON)
            .map_err(db_err)?;
        let rows = st
            .query_map([module], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        let out: Vec<String> = rows
            .collect::<std::result::Result<_, _>>()
            .map_err(db_err)?;
        note_edge_rows(out.len());
        Ok(out)
    }

    /// Toutes les paires (source, cible) de `edges`, en une requête (communautés d'une passe
    /// incrémentale, DEC-120). Les lectures passent par la connexion de la transaction de la
    /// passe : elles voient ses écritures. Comptées à part des lignes de `edges` rendues.
    pub(crate) fn edge_pairs(&self) -> Result<Vec<(String, String)>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT source, target FROM edges")
            .map_err(db_err)?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(db_err)?;
        let out: Vec<(String, String)> = rows
            .collect::<std::result::Result<_, _>>()
            .map_err(db_err)?;
        note_community_pairs(out.len());
        Ok(out)
    }

    /// Les `limit` nœuds de plus haut degré, par agrégat SQLite (DEC-078).
    pub(crate) fn top_degrees(&self, limit: usize) -> Result<Vec<(String, u64)>> {
        let mut st = self
            .conn
            .prepare_cached(SUMMARY_TOP_DEGREES)
            .map_err(db_err)?;
        let rows = st
            .query_map([limit as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
            })
            .map_err(db_err)?;
        let out: Vec<(String, u64)> = rows
            .collect::<std::result::Result<_, _>>()
            .map_err(db_err)?;
        note_edge_rows(out.len());
        Ok(out)
    }

    /// Nombre de mentions de chaque concept mentionné, par agrégat SQLite (DEC-078).
    pub(crate) fn concept_mentions(&self) -> Result<Vec<(String, u64)>> {
        let mut st = self.conn.prepare_cached(SUMMARY_MENTIONS).map_err(db_err)?;
        let rows = st
            .query_map([], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
            })
            .map_err(db_err)?;
        let out: Vec<(String, u64)> = rows
            .collect::<std::result::Result<_, _>>()
            .map_err(db_err)?;
        note_edge_rows(out.len());
        Ok(out)
    }

    /// Références comptées non résolues par la dernière passe (index partiel, DEC-076).
    pub fn count_unresolved(&self) -> Result<usize> {
        let n: i64 = self
            .conn
            .prepare_cached(COUNT_UNRESOLVED)
            .map_err(db_err)?
            .query_row([], |r| r.get(0))
            .map_err(db_err)?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// Degré de chaque fichier (REQ-280) : liens du graphe, hors `contains`, dont un nœud déclaré
    /// par le fichier (hors `package:`) est la source ou la cible. Fichier absent = 0.
    pub fn file_degrees(&self) -> Result<HashMap<String, u64>> {
        let mut out: HashMap<String, u64> = HashMap::new();
        for sql in [
            "SELECT d.file, COUNT(*) FROM declarations d JOIN edges e ON e.source = d.node
             WHERE e.kind <> 'contains' AND d.node NOT LIKE 'package:%' GROUP BY d.file",
            "SELECT d.file, COUNT(*) FROM declarations d JOIN edges e ON e.target = d.node
             WHERE e.kind <> 'contains' AND d.node NOT LIKE 'package:%' GROUP BY d.file",
        ] {
            let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
            let rows = st
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
                .map_err(db_err)?;
            for row in rows {
                let (file, n) = row.map_err(db_err)?;
                *out.entry(file).or_insert(0) += u64::try_from(n).unwrap_or(0);
            }
        }
        Ok(out)
    }

    /// Couples (fichier, identifiant de nœud) des déclarations.
    pub fn declarations(&self) -> Result<Vec<(String, String)>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT file, node FROM declarations ORDER BY file, node")
            .map_err(db_err)?;
        let rows = st
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(db_err)?;
        rows.map(|r| r.map_err(db_err)).collect()
    }

    /// Triplets (fichier, identifiant de nœud, nom court) des déclarations sans doc, dans l'ordre
    /// (fichier, identifiant) : celles qu'on demande au LLM (DEC-180). Un graphe de schéma 11 en
    /// lecture seule n'a pas de colonne `doc` : toutes ses déclarations sont rendues.
    pub fn undocumented_short_names(&self) -> Result<Vec<(String, String, String)>> {
        let sql = if self.version >= SCHEMA_WITHOUT_USED_AT {
            "SELECT file, node, short FROM declarations WHERE doc IS NULL AND origin = 'parse' ORDER BY file, node"
        } else {
            "SELECT file, node, short FROM declarations ORDER BY file, node"
        };
        let mut st = self.conn.prepare_cached(sql).map_err(db_err)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                ))
            })
            .map_err(db_err)?;
        rows.map(|r| r.map_err(db_err)).collect()
    }

    /// Empreinte des nœuds de l'entrée d'un chemin (tests).
    #[cfg(test)]
    pub(crate) fn entry_nodes_hash(&self, path: &str) -> Option<String> {
        self.conn
            .query_row(
                "SELECT nodes_hash FROM enrichments WHERE path = ?1",
                [path],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// Bases des enrichissements delta (REQ-291, DEC-223) : pour chaque chemin donné dont l'entrée
    /// de la clé actuelle (modèle, langue, version du prompt du chemin) est marquée (`nodes_hash`
    /// NULL), sa charge utile réduite aux nœuds encore déclarés (`filter_payload`). Une entrée
    /// d'une autre clé, ou illisible, n'est pas une base (AC-291-5).
    pub fn delta_bases(&self, paths: &[String]) -> Result<HashMap<String, Enrichment>> {
        let mut out = HashMap::new();
        if self.version < SCHEMA_VERSION || paths.is_empty() {
            return Ok(out);
        }
        let wanted: std::collections::HashSet<&str> = paths.iter().map(String::as_str).collect();
        let mut st = self
            .conn
            .prepare_cached(&format!(
                "SELECT e.path, e.prompt_version, e.payload FROM enrichments e
                 JOIN files f ON f.path = e.path AND f.hash = e.content_hash
                 WHERE f.state = 'indexed' AND e.nodes_hash IS NULL
                   AND e.model IN (SELECT value FROM json_each({NAMES_SQL}))
                   AND e.language IS (SELECT value FROM meta WHERE key = 'enrich_language')
                 ORDER BY e.used_at DESC, e.rowid DESC"
            ))
            .map_err(db_err)?;
        let rows: Vec<(String, u32, String)> = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(db_err)?
            .collect::<std::result::Result<_, _>>()
            .map_err(db_err)?;
        let mut decl = self
            .conn
            .prepare_cached("SELECT node FROM declarations WHERE file = ?1")
            .map_err(db_err)?;
        for (path, version, json) in rows {
            if !wanted.contains(path.as_str())
                || out.contains_key(&path)
                || version != self.prompt_versions.of_path(&path)
            {
                continue;
            }
            let Ok(payload) = serde_json::from_str::<Payload>(&json) else {
                continue;
            };
            if payload.v > PAYLOAD_VERSION {
                continue;
            }
            let declared: std::collections::HashSet<String> = decl
                .query_map([&path], |r| r.get::<_, String>(0))
                .map_err(db_err)?
                .collect::<std::result::Result<_, _>>()
                .map_err(db_err)?;
            let (summaries, concepts, refs, _) = filter_payload(payload, &declared);
            let concepts = concepts
                .into_iter()
                .map(|n| crate::llm::enrich::Concept {
                    sections: refs
                        .iter()
                        .filter(|r| r.kind == EdgeKind::Mentions && r.target_name == n.qualified)
                        .map(|r| r.source.clone())
                        .collect(),
                    name: n.qualified,
                    summary: n.summary,
                })
                .collect();
            out.insert(
                path,
                Enrichment {
                    summaries,
                    concepts,
                    ..Enrichment::default()
                },
            );
        }
        Ok(out)
    }

    /// Parmi `files`, ceux qui déclarent encore le nœud `document:<chemin>` (requête ciblée
    /// par clé primaire, sans charger toute la table des déclarations).
    pub fn files_declaring_document(&self, files: &[&str]) -> Result<Vec<String>> {
        let mut st = self
            .conn
            .prepare_cached("SELECT 1 FROM declarations WHERE file = ?1 AND node = ?2")
            .map_err(db_err)?;
        let mut found = Vec::new();
        for f in files {
            if st
                .exists(rusqlite::params![f, format!("document:{f}")])
                .map_err(db_err)?
            {
                found.push((*f).to_string());
            }
        }
        Ok(found)
    }

    pub fn files(&self) -> Result<Vec<FileRecord>> {
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT path, hash, size, mtime, recorded_at, state FROM files ORDER BY path",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (path, hash, size, mtime, recorded_at, state) = row.map_err(db_err)?;
            out.push(FileRecord {
                path,
                hash,
                size: size.max(0) as u64,
                mtime,
                recorded_at,
                state: match state.as_str() {
                    "indexed" => FileState::Indexed,
                    _ => FileState::Pending,
                },
            });
        }
        Ok(out)
    }

    /// Valeur du mode de journalisation (« wal » attendu).
    pub fn journal_mode(&self) -> Result<String> {
        self.conn
            .pragma_query_value(None, "journal_mode", |r| r.get(0))
            .map_err(db_err)
    }

    pub fn schema_version(&self) -> Result<i32> {
        self.user_version()
    }

    /// Vrai si le graphe ouvert a l'index plein texte `nodes_fts` (schéma 16 ou plus).
    pub fn has_text_index(&self) -> bool {
        self.version >= SCHEMA_VERSION
    }

    /// Score `bm25(nodes_fts, 3.0, 2.0, 1.0)` de chaque nœud trouvé par la requête FTS5 `query`
    /// (plus petit = plus pertinent) : identifiant -> score. Vide sans index ou pour une requête
    /// vide. La requête est construite par nephila (mots entre guillemets), jamais un texte de
    /// l'utilisateur.
    pub fn text_scores(&self, query: &str) -> Result<HashMap<String, f64>> {
        if !self.has_text_index() || query.trim().is_empty() {
            return Ok(HashMap::new());
        }
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT n.id, bm25(nodes_fts, 3.0, 2.0, 1.0) FROM nodes_fts \
                 JOIN nodes n ON n.rowid = nodes_fts.rowid WHERE nodes_fts MATCH ?1",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map([query], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, f64>(1)?))
            })
            .map_err(db_err)?;
        rows.collect::<std::result::Result<_, _>>().map_err(db_err)
    }

    /// Résumé global du dépôt et son horodatage (millisecondes Unix), s'il existe.
    pub fn summary(&self) -> Result<Option<(String, i64)>> {
        match self
            .conn
            .prepare_cached("SELECT text, computed_at FROM summary WHERE id = 1")
            .map_err(db_err)?
            .query_row([], |r| Ok((r.get(0)?, r.get(1)?)))
        {
            Ok(t) => Ok(Some(t)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    pub fn set_summary(&mut self, text: &str, computed_at: i64) -> Result<()> {
        self.ensure_writable()?;
        self.end_fresh();
        set_summary_tx(&self.conn, text, computed_at)
    }

    /// Vrai si les communautés sont calculées (DEC-120). Règle : schéma 9 ou plus et au moins une
    /// ligne dans `communities`, ou graphe sans nœud dont la passe est faite (un graphe vide
    /// marqué `à jour` au schéma 9 compte comme calculé, avec zéro communauté). Un schéma 5 à 8,
    /// lu sans migration, n'a pas de communautés : non calculées, sans erreur.
    pub fn communities_computed(&self) -> Result<bool> {
        if self.version < SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            return Ok(false);
        }
        if self.count("communities")? > 0 {
            return Ok(true);
        }
        Ok(self.count("nodes")? == 0
            && self.read_resolution_marker()?.as_deref() == Some(RESOLUTION_DONE))
    }

    /// Communautés triées par identifiant (vide si non calculées).
    pub fn community_list(&self) -> Result<Vec<CommunityRow>> {
        if self.version < SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            return Ok(Vec::new());
        }
        let mut st = self
            .conn
            .prepare_cached(if self.version > SCHEMA_WITHOUT_SUBSYSTEMS {
                "SELECT id, label, pivot, size, cohesion, description FROM communities ORDER BY id"
            } else {
                "SELECT id, label, pivot, size, cohesion, NULL FROM communities ORDER BY id"
            })
            .map_err(db_err)?;
        let rows = st.query_map([], community_row).map_err(db_err)?;
        rows.collect::<std::result::Result<_, _>>().map_err(db_err)
    }

    /// Communauté d'identifiant `id`.
    pub fn community(&self, id: i64) -> Result<Option<CommunityRow>> {
        if self.version < SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            return Ok(None);
        }
        let mut st = self
            .conn
            .prepare_cached(if self.version > SCHEMA_WITHOUT_SUBSYSTEMS {
                "SELECT id, label, pivot, size, cohesion, description FROM communities WHERE id = ?1"
            } else {
                "SELECT id, label, pivot, size, cohesion, NULL FROM communities WHERE id = ?1"
            })
            .map_err(db_err)?;
        match st.query_row([id], community_row) {
            Ok(r) => Ok(Some(r)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Vrai si le cache des noms de sous-systèmes est vide (DEC-196) ; un schéma < 14, lu sans
    /// migration, n'a pas la table.
    pub fn subsystem_names_empty(&self) -> Result<bool> {
        if self.version <= SCHEMA_WITHOUT_SUBSYSTEMS {
            return Ok(true);
        }
        Ok(self.count("subsystem_names")? == 0)
    }

    /// Nom et description en cache pour l'empreinte `fingerprint` (REQ-262).
    pub fn subsystem_name(&self, fingerprint: &str) -> Result<Option<(String, String)>> {
        if self.version <= SCHEMA_WITHOUT_SUBSYSTEMS {
            return Ok(None);
        }
        let mut st = self
            .conn
            .prepare_cached("SELECT name, description FROM subsystem_names WHERE fingerprint = ?1")
            .map_err(db_err)?;
        match st.query_row([fingerprint], |r| Ok((r.get(0)?, r.get(1)?))) {
            Ok(r) => Ok(Some(r)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Écrit aussitôt une réponse valide dans le cache et ne garde que les 5 000 lignes les plus
    /// récentes (AC-262-6).
    pub fn put_subsystem_name(
        &mut self,
        fingerprint: &str,
        name: &str,
        description: &str,
    ) -> Result<()> {
        self.ensure_writable()?;
        let tx = self.conn.transaction().map_err(db_err)?;
        tx.execute(
            "INSERT OR REPLACE INTO subsystem_names(fingerprint, name, description) VALUES (?1, ?2, ?3)",
            params![fingerprint, name, description],
        )
        .map_err(db_err)?;
        tx.execute(
            "DELETE FROM subsystem_names WHERE rowid NOT IN
                 (SELECT rowid FROM subsystem_names ORDER BY rowid DESC LIMIT ?1)",
            [SUBSYSTEM_NAMES_KEPT],
        )
        .map_err(db_err)?;
        tx.commit().map_err(db_err)
    }

    /// Remplace `label` et `description` des communautés `(id, nom, description)`, en une
    /// transaction (REQ-262).
    pub fn apply_subsystem_names(&mut self, names: &[(i64, String, String)]) -> Result<()> {
        self.ensure_writable()?;
        let tx = self.conn.transaction().map_err(db_err)?;
        {
            let mut up = tx
                .prepare_cached("UPDATE communities SET label = ?2, description = ?3 WHERE id = ?1")
                .map_err(db_err)?;
            for (id, name, description) in names {
                up.execute(params![id, name, description]).map_err(db_err)?;
            }
        }
        tx.commit().map_err(db_err)
    }

    /// Identifiant de la communauté du nœud `node_id`.
    pub fn community_of(&self, node_id: &str) -> Result<Option<i64>> {
        if self.version < SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            return Ok(None);
        }
        let mut st = self
            .conn
            .prepare_cached("SELECT community FROM node_communities WHERE node = ?1")
            .map_err(db_err)?;
        match st.query_row([node_id], |r| r.get(0)) {
            Ok(c) => Ok(Some(c)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(db_err(e)),
        }
    }

    /// Degré de chaque membre de la communauté `id` (liens sortants et entrants ; un lien d'un
    /// nœud vers lui-même compte deux fois, comme dans le résumé), par agrégat limité aux membres.
    pub fn community_degrees(&self, id: i64) -> Result<std::collections::HashMap<String, u64>> {
        if self.version < SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            return Ok(std::collections::HashMap::new());
        }
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT m.node,
                        (SELECT COUNT(*) FROM edges e WHERE e.source = m.node)
                      + (SELECT COUNT(*) FROM edges e WHERE e.target = m.node)
                 FROM node_communities m WHERE m.community = ?1",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map([id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? as u64))
            })
            .map_err(db_err)?;
        rows.collect::<std::result::Result<_, _>>().map_err(db_err)
    }

    /// Nœuds de la communauté `id`, triés par identifiant.
    pub fn community_members(&self, id: i64) -> Result<Vec<Node>> {
        if self.version < SCHEMA_WITHOUT_ENRICH_LANGUAGE {
            return Ok(Vec::new());
        }
        let mut st = self
            .conn
            .prepare_cached(
                "SELECT n.id, n.kind, n.qualified, n.short, n.file, n.subkind, n.summary
                 FROM node_communities c JOIN nodes n ON n.id = c.node
                 WHERE c.community = ?1 ORDER BY n.id",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map([id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                    r.get::<_, Option<String>>(6)?,
                ))
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for row in rows {
            let (id, kind, qualified, short, file, subkind, summary) = row.map_err(db_err)?;
            out.push(Node {
                id,
                kind: NodeKind::parse(&kind)?,
                qualified,
                short,
                file,
                subkind: subkind.as_deref().map(SubKind::parse).transpose()?,
                summary,
            });
        }
        note_node_rows(out.len());
        Ok(out)
    }
}

/// Écrit dans `tx` la différence entre les liens stockés et `edges`.
fn replace_edges_tx(tx: &rusqlite::Connection, edges: &[Edge]) -> Result<()> {
    // Seule la différence avec les liens stockés est écrite : après une mise à jour, presque
    // tous les liens sont inchangés et les réécrire tous coûterait plusieurs secondes.
    let wanted: std::collections::HashSet<(&str, &str, &str)> = edges
        .iter()
        .map(|e| (e.source.as_str(), e.target.as_str(), e.kind.as_str()))
        .collect();
    let stale: Vec<(String, String, String)> = {
        let mut st = tx
            .prepare_cached("SELECT source, target, kind FROM edges")
            .map_err(db_err)?;
        let rows = st
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map_err(db_err)?;
        let mut stale = Vec::new();
        let mut present: std::collections::HashSet<(String, String, String)> =
            std::collections::HashSet::new();
        for row in rows {
            let (s, t, k): (String, String, String) = row.map_err(db_err)?;
            note_edge_rows(1);
            if wanted.contains(&(s.as_str(), t.as_str(), k.as_str())) {
                present.insert((s, t, k));
            } else {
                stale.push((s, t, k));
            }
        }
        drop(st);
        let mut ins = tx
            .prepare_cached("INSERT OR IGNORE INTO edges(source, target, kind) VALUES (?1, ?2, ?3)")
            .map_err(db_err)?;
        for e in edges {
            let key = (
                e.source.clone(),
                e.target.clone(),
                e.kind.as_str().to_string(),
            );
            if !present.contains(&key) {
                ins.execute(params![e.source, e.target, e.kind.as_str()])
                    .map_err(db_err)?;
            }
        }
        stale
    };
    let mut del = tx
        .prepare_cached("DELETE FROM edges WHERE source = ?1 AND target = ?2 AND kind = ?3")
        .map_err(db_err)?;
    for (s, t, k) in &stale {
        del.execute(params![s, t, k]).map_err(db_err)?;
    }
    drop(del);
    Ok(())
}

/// Remplace dans `tx` les nœuds `dependency` dérivés. Renvoie ceux que l'opération crée et ceux
/// qu'elle supprime, nets (un nœud supprimé puis recréé à l'identique n'est ni l'un ni l'autre).
fn replace_dependencies_tx(tx: &rusqlite::Connection, deps: &[Node]) -> Result<ChangeLog> {
    let before: std::collections::BTreeSet<String> = {
        let mut st = tx
            .prepare_cached(
                "SELECT id FROM nodes WHERE kind = 'dependency'
                 AND NOT EXISTS (SELECT 1 FROM declarations WHERE node = nodes.id)",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        let ids: std::collections::BTreeSet<String> = rows
            .collect::<std::result::Result<_, _>>()
            .map_err(db_err)?;
        // Lecture de lignes de `nodes` (les dépendances actuelles) : comptée.
        note_node_rows(ids.len());
        ids
    };
    let mut log = ChangeLog::default();
    tx.prepare_cached(
        "DELETE FROM nodes WHERE kind = 'dependency'
             AND NOT EXISTS (SELECT 1 FROM declarations WHERE node = nodes.id)",
    )
    .map_err(db_err)?
    .execute([])
    .map_err(db_err)?;
    {
        let mut ins = tx
                .prepare_cached(
                    "INSERT OR IGNORE INTO nodes(id, kind, qualified, short, file, subkind, summary, qualified_rev)
                     VALUES (?1, 'dependency', ?2, ?3, NULL, NULL, NULL, ?4)",
                )
                .map_err(db_err)?;
        let mut kept = std::collections::BTreeSet::new();
        for n in deps {
            let inserted = ins
                .execute(params![
                    n.id,
                    n.qualified,
                    n.short,
                    reverse_qualified(&n.qualified)
                ])
                .map_err(db_err)?;
            if inserted > 0 {
                kept.insert(n.id.clone());
                if !before.contains(&n.id) {
                    log.inserted.insert(n.id.clone());
                }
            }
        }
        log.deleted = before.difference(&kept).cloned().collect();
    }
    Ok(log)
}

/// Dans la transaction d'une écriture de nœuds, de déclarations ou de références : écrit
/// `à résoudre` si le marqueur ne l'est pas déjà (`stale`).
fn mark_stale_tx(stale: bool, tx: &rusqlite::Connection) -> Result<()> {
    if !stale {
        set_resolution_tx(tx, RESOLUTION_PENDING)?;
    }
    Ok(())
}

/// Écrit `meta.resolution` (DEC-076).
fn set_resolution_tx(conn: &rusqlite::Connection, value: &str) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO meta(key, value) VALUES ('resolution', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
    )
    .map_err(db_err)?
    .execute([value])
    .map_err(db_err)?;
    Ok(())
}

/// Insère les dépendances dérivées manquantes ; le journal retient celles réellement créées.
fn insert_derived_dependencies(
    conn: &rusqlite::Connection,
    dependencies: &[Node],
    log: &mut ChangeLog,
) -> Result<()> {
    let mut ins = conn.prepare_cached(INSERT_DEPENDENCY).map_err(db_err)?;
    for n in dependencies {
        let added = ins
            .execute(params![
                n.id,
                n.qualified,
                n.short,
                reverse_qualified(&n.qualified)
            ])
            .map_err(db_err)?;
        if added > 0 {
            log.inserted.insert(n.id.clone());
        }
    }
    Ok(())
}

/// Différence des liens sortants (hors `contains`) de chaque source réévaluée. Rend les
/// dépendances dérivées dont un lien `depends_on` a été supprimé.
fn diff_source_edges(
    conn: &rusqlite::Connection,
    sources: &[(String, Vec<Edge>)],
) -> Result<std::collections::BTreeSet<String>> {
    use std::collections::{BTreeSet, HashSet};
    let dependency_prefix = format!("{}:", NodeKind::Dependency.as_str());
    let depends_on = EdgeKind::DependsOn.as_str();
    let mut candidates: BTreeSet<String> = BTreeSet::new();
    for (source, wanted) in sources {
        let stored: Vec<(String, String)> = {
            let mut st = conn.prepare_cached(STORED_REF_EDGES).map_err(db_err)?;
            let rows = st
                .query_map([source], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(db_err)?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(db_err)?
        };
        note_edge_rows(stored.len());
        let wanted_set: HashSet<(&str, &str)> = wanted
            .iter()
            .map(|e| (e.target.as_str(), e.kind.as_str()))
            .collect();
        let mut del = conn.prepare_cached(DELETE_EDGE).map_err(db_err)?;
        for (t, k) in &stored {
            if !wanted_set.contains(&(t.as_str(), k.as_str())) {
                del.execute(params![source, t, k]).map_err(db_err)?;
                if k == depends_on && t.starts_with(&dependency_prefix) {
                    candidates.insert(t.clone());
                }
            }
        }
        let stored_set: HashSet<(&str, &str)> = stored
            .iter()
            .map(|(t, k)| (t.as_str(), k.as_str()))
            .collect();
        let mut ins = conn.prepare_cached(INSERT_EDGE).map_err(db_err)?;
        for e in wanted {
            if !stored_set.contains(&(e.target.as_str(), e.kind.as_str())) {
                ins.execute(params![e.source, e.target, e.kind.as_str()])
                    .map_err(db_err)?;
            }
        }
    }
    Ok(candidates)
}

/// Différence des liens `contains` entrants de chaque cible réévaluée.
fn diff_contains_edges(
    conn: &rusqlite::Connection,
    contained: &[(String, Vec<Edge>)],
) -> Result<()> {
    use std::collections::HashSet;
    let contains = EdgeKind::Contains.as_str();
    for (target, wanted) in contained {
        let stored: Vec<String> = {
            let mut st = conn.prepare_cached(STORED_CONTAINS).map_err(db_err)?;
            let rows = st
                .query_map([target], |r| r.get::<_, String>(0))
                .map_err(db_err)?;
            rows.collect::<std::result::Result<_, _>>()
                .map_err(db_err)?
        };
        note_edge_rows(stored.len());
        let wanted_set: HashSet<&str> = wanted.iter().map(|e| e.source.as_str()).collect();
        let mut del = conn.prepare_cached(DELETE_EDGE).map_err(db_err)?;
        for s in &stored {
            if !wanted_set.contains(s.as_str()) {
                del.execute(params![s, target, contains]).map_err(db_err)?;
            }
        }
        let stored_set: HashSet<&str> = stored.iter().map(String::as_str).collect();
        let mut ins = conn.prepare_cached(INSERT_EDGE).map_err(db_err)?;
        for e in wanted {
            if !stored_set.contains(e.source.as_str()) {
                ins.execute(params![e.source, e.target, contains])
                    .map_err(db_err)?;
            }
        }
    }
    Ok(())
}

/// Supprime les dépendances dérivées qui n'ont plus de lien `depends_on` entrant ; le journal
/// retient celles réellement supprimées.
fn delete_unused_dependencies(
    conn: &rusqlite::Connection,
    candidates: &std::collections::BTreeSet<String>,
    log: &mut ChangeLog,
) -> Result<()> {
    for id in candidates {
        let still_used = conn
            .prepare_cached(DEPENDS_ON_ENTERING)
            .map_err(db_err)?
            .exists([id])
            .map_err(db_err)?;
        if !still_used {
            let gone = conn
                .prepare_cached(DELETE_DEPENDENCY)
                .map_err(db_err)?
                .execute([id])
                .map_err(db_err)?;
            if gone > 0 {
                log.deleted.insert(id.clone());
            }
        }
    }
    Ok(())
}

/// Une communauté stockée (DEC-120) : `pivot` = identifiant du nœud pivot.
#[derive(Debug, Clone, PartialEq)]
pub struct CommunityRow {
    pub id: i64,
    pub label: String,
    pub pivot: String,
    pub size: i64,
    pub cohesion: f64,
    /// Description du sous-système (DEC-196) ; `None` sans nom de sous-système.
    pub description: Option<String>,
}

fn community_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<CommunityRow> {
    Ok(CommunityRow {
        id: r.get(0)?,
        label: r.get(1)?,
        pivot: r.get(2)?,
        size: r.get(3)?,
        cohesion: r.get(4)?,
        description: r.get(5)?,
    })
}

/// Remplace le contenu des deux tables des communautés : vide, puis insère `rows` et `members`
/// (nœud, communauté). Fait partie de la transaction de l'appelant (DEC-120).
pub fn replace_communities_tx(
    tx: &rusqlite::Connection,
    rows: &[CommunityRow],
    members: &[(String, i64)],
) -> Result<()> {
    tx.prepare_cached("DELETE FROM node_communities")
        .map_err(db_err)?
        .execute([])
        .map_err(db_err)?;
    tx.prepare_cached("DELETE FROM communities")
        .map_err(db_err)?
        .execute([])
        .map_err(db_err)?;
    let mut ins = tx
        .prepare_cached(
            "INSERT INTO communities(id, label, pivot, size, cohesion) VALUES (?1, ?2, ?3, ?4, ?5)",
        )
        .map_err(db_err)?;
    for c in rows {
        ins.execute(params![c.id, c.label, c.pivot, c.size, c.cohesion])
            .map_err(db_err)?;
    }
    let mut ins = tx
        .prepare_cached("INSERT INTO node_communities(node, community) VALUES (?1, ?2)")
        .map_err(db_err)?;
    for (node, community) in members {
        ins.execute(params![node, community]).map_err(db_err)?;
    }
    Ok(())
}

/// Écrit les deux tables des communautés, puis le résumé (DEC-120) ; rend la durée de l'écriture
/// des communautés.
fn write_pass_summary(
    tx: &rusqlite::Connection,
    done: &PassSummary,
) -> Result<std::time::Duration> {
    let started = std::time::Instant::now();
    replace_communities_tx(tx, &done.communities, &done.members)?;
    let elapsed = started.elapsed();
    set_summary_tx(tx, &done.text, done.computed_at)?;
    Ok(elapsed)
}

fn set_summary_tx(conn: &rusqlite::Connection, text: &str, computed_at: i64) -> Result<()> {
    conn.prepare_cached(
        "INSERT INTO summary(id, text, computed_at) VALUES (1, ?1, ?2)
         ON CONFLICT(id) DO UPDATE SET text = excluded.text, computed_at = excluded.computed_at",
    )
    .map_err(db_err)?
    .execute(params![text, computed_at])
    .map_err(db_err)?;
    Ok(())
}

/// Résultat de l'enrichissement d'un fichier, à écrire par `Store::apply_enrichments`.
#[derive(Debug, Clone)]
pub struct EnrichmentWrite {
    pub path: String,
    /// Empreinte du contenu enrichi.
    pub hash: String,
    /// Couples (identifiant de nœud, résumé).
    pub summaries: Vec<(String, String)>,
    pub concepts: Vec<Node>,
    pub refs: Vec<Ref>,
    /// Nom du modèle servi, lu dans les réponses (REQ-278) ; `None` sans réponse du LLM.
    pub served_model: Option<String>,
    /// Clés des appels conservables du plan du fichier : ses seules lignes de `enrich_calls`
    /// restent (REQ-226) ; vide pour un lot, un appel unique, une copie ou un fichier sans appel.
    pub call_keys: Vec<String>,
}

/// Résultat validé d'un appel d'un fichier envoyé seul, à conserver (REQ-226).
#[derive(Debug, Clone)]
pub struct CallWrite {
    pub path: String,
    pub key: String,
    pub result: Enrichment,
}

/// Numéro de format de la charge utile d'un appel conservé.
const CALL_PAYLOAD_VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct CallConcept {
    name: String,
    summary: Option<String>,
    sections: Vec<String>,
}

/// Charge utile d'une ligne de `enrich_calls` : `{"v":1,"summaries":…,"concepts":…,"rejected":…}`.
#[derive(Serialize, Deserialize)]
struct CallPayload {
    v: u32,
    summaries: Vec<(String, String)>,
    concepts: Vec<CallConcept>,
    rejected: Vec<String>,
}

impl CallPayload {
    fn of(e: &Enrichment) -> CallPayload {
        CallPayload {
            v: CALL_PAYLOAD_VERSION,
            summaries: e.summaries.clone(),
            concepts: e
                .concepts
                .iter()
                .map(|c| CallConcept {
                    name: c.name.clone(),
                    summary: c.summary.clone(),
                    sections: c.sections.clone(),
                })
                .collect(),
            rejected: e.rejected.clone(),
        }
    }

    fn into_enrichment(self) -> Enrichment {
        Enrichment {
            served: Vec::new(),
            summaries: self.summaries,
            concepts: self
                .concepts
                .into_iter()
                .map(|c| Concept {
                    name: c.name,
                    summary: c.summary,
                    sections: c.sections,
                })
                .collect(),
            rejected: self.rejected,
        }
    }
}

/// Ce qui fait la requête d'un appel : la clé d'un appel conservé en est l'empreinte (REQ-226,
/// DEC-225). Ni le rang, ni le total, ni l'extrait, ni l'en-tête répété, ni `known` n'y entrent.
#[derive(Debug, Clone, Copy)]
pub struct CallKeyParts<'a> {
    pub model: &'a str,
    pub language: &'a str,
    /// Version du prompt de la famille du chemin.
    pub prompt_version: u32,
    pub path: &'a str,
    /// Corps du morceau : son texte sans l'en-tête répété.
    pub body: &'a str,
    pub requested: &'a [String],
}

/// BLAKE3 hexadécimal du tableau JSON des éléments de `CallKeyParts` (REQ-226).
pub fn call_key(p: &CallKeyParts<'_>) -> String {
    let json = serde_json::json!([
        p.model,
        p.language,
        p.prompt_version,
        p.path,
        p.body,
        p.requested,
    ]);
    blake3::hash(json.to_string().as_bytes())
        .to_hex()
        .to_string()
}

/// Écrit (ou remplace) la ligne d'un appel conservé.
fn write_call(tx: &rusqlite::Transaction<'_>, call: &CallWrite) -> Result<()> {
    let json = serde_json::to_string(&CallPayload::of(&call.result))
        .map_err(|e| Error::Message(format!("résultat d'appel non sérialisable : {e}")))?;
    tx.prepare_cached(
        "INSERT OR REPLACE INTO enrich_calls(path, call_key, payload) VALUES (?1, ?2, ?3)",
    )
    .map_err(db_err)?
    .execute(params![call.path, call.key, json])
    .map_err(db_err)?;
    Ok(())
}

/// Écrit l'enrichissement d'un fichier dans la transaction `tx` : déclarations et références
/// `llm`, résumés, puis entrée d'enrichissement conservé.
fn write_enrichment(
    tx: &rusqlite::Transaction<'_>,
    model: &str,
    language: &str,
    item: &EnrichmentWrite,
    track: bool,
    versions: &PromptVersions,
) -> Result<ChangeLog> {
    let EnrichmentWrite {
        path,
        hash,
        summaries,
        concepts: concept_nodes,
        refs,
        served_model,
        call_keys,
    } = item;
    require_known(tx, path)?;
    // Les lignes du chemin dont la clé n'est pas dans le plan disparaissent (REQ-226).
    let keys = serde_json::to_string(call_keys)
        .map_err(|e| Error::Message(format!("clés d'appels non sérialisables : {e}")))?;
    tx.prepare_cached(
        "DELETE FROM enrich_calls WHERE path = ?1
         AND call_key NOT IN (SELECT value FROM json_each(?2))",
    )
    .map_err(db_err)?
    .execute(params![path, keys])
    .map_err(db_err)?;
    let mut touched = Touched::new(track);
    apply_enrichment_tx(tx, path, summaries, concept_nodes, refs, &mut touched)?;
    finish_file(tx, path, &mut touched)?;
    let payload = Payload {
        v: PAYLOAD_VERSION,
        summaries: summaries.to_vec(),
        concepts: concept_nodes
            .iter()
            .map(|n| PayloadConcept {
                name: n.qualified.clone(),
                summary: n.summary.clone(),
            })
            .collect(),
        refs: refs
            .iter()
            .map(|r| PayloadRef {
                source: r.source.clone(),
                kind: r.kind.as_str().to_string(),
                target: r.target_name.clone(),
            })
            .collect(),
    };
    let json = serde_json::to_string(&payload)
        .map_err(|e| Error::Message(format!("enrichissement non sérialisable : {e}")))?;
    let nodes_hash = nodes_hash_of(&enrichable_ids(tx, path)?);
    tx.prepare_cached(
        "INSERT INTO enrichments(path, content_hash, model, prompt_version, payload, language, used_at, served_model, nodes_hash)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(path, content_hash, model, prompt_version, language)
         DO UPDATE SET payload = excluded.payload, used_at = excluded.used_at,
                       served_model = excluded.served_model, nodes_hash = excluded.nodes_hash",
    )
    .map_err(db_err)?
    .execute(params![
        path,
        hash,
        model,
        versions.of_path(path),
        json,
        language,
        now_ms(),
        served_model,
        nodes_hash
    ])
    .map_err(db_err)?;
    Ok(touched.log)
}

fn require_known(tx: &rusqlite::Transaction<'_>, path: &str) -> Result<()> {
    let known: bool = tx
        .prepare_cached("SELECT 1 FROM files WHERE path = ?1")
        .map_err(db_err)?
        .query_row([path], |_| Ok(true))
        .unwrap_or(false);
    if known {
        Ok(())
    } else {
        Err(Error::Message(format!(
            "fichier inconnu du graphe : {path}"
        )))
    }
}

/// Efface les résumés posés par un fichier dans ses déclarations (ceux d'autres déclarants d'un
/// nœud partagé restent) et note les nœuds concernés ; la projection est faite par `finish_file`.
fn clear_summaries(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    touched: &mut Touched,
) -> Result<()> {
    tx.prepare_cached(
        "UPDATE declarations SET summary = doc WHERE file = ?1 AND summary IS NOT doc",
    )
    .map_err(db_err)?
    .execute([path])
    .map_err(db_err)?;
    let declared = declared_by(tx, path)?;
    if touched.track && touched.declared_before.is_none() {
        touched.declared_before = Some(declared.iter().cloned().collect());
    }
    touched.extend(declared);
    Ok(())
}

/// Fin du travail d'un fichier (DEC-075) : projection unique de chaque nœud touché, puis
/// suppression de ceux qui n'ont plus de déclaration (liens attachés compris).
fn finish_file(tx: &rusqlite::Transaction<'_>, path: &str, touched: &mut Touched) -> Result<()> {
    let ids: Vec<&String> = touched.ids.iter().collect();
    refresh_nodes(tx, &ids)?;
    let mut deleted = Vec::new();
    {
        let mut del = tx
            .prepare_cached(
                "DELETE FROM nodes WHERE id = ?1
                 AND NOT EXISTS (SELECT 1 FROM declarations WHERE node = nodes.id)",
            )
            .map_err(db_err)?;
        for id in &ids {
            if del.execute([id]).map_err(db_err)? > 0 {
                deleted.push((*id).clone());
            }
        }
    }
    if touched.track {
        // Différence nette des nœuds déclarés par le fichier (DEC-077 point 1).
        let before = touched.declared_before.take().unwrap_or_default();
        let after: std::collections::BTreeSet<String> =
            declared_by(tx, path)?.into_iter().collect();
        touched
            .log
            .declarations_changed
            .extend(before.symmetric_difference(&after).cloned());
        touched.log.deleted.extend(deleted);
    }
    Ok(())
}

fn declared_by(tx: &rusqlite::Transaction<'_>, path: &str) -> Result<Vec<String>> {
    let mut st = tx
        .prepare_cached("SELECT node FROM declarations WHERE file = ?1")
        .map_err(db_err)?;
    let rows = st
        .query_map([path], |r| r.get::<_, String>(0))
        .map_err(db_err)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db_err)
}

/// Liens sortants d'un nœud (`edges_at`) : parcours de l'index de la clé primaire.
pub(crate) const EDGES_OUT: &str =
    "SELECT target, kind FROM edges WHERE source = ?1 ORDER BY target, kind";
/// Liens entrants d'un nœud (`edges_at`) : parcours de `idx_edges_target`.
pub(crate) const EDGES_IN: &str =
    "SELECT source, kind FROM edges WHERE target = ?1 ORDER BY source, kind";
/// Projection d'un nœud sur ses déclarations (`refresh_nodes`).
pub(crate) const REFRESH_NODE: &str = "UPDATE nodes SET
               short = (SELECT short FROM declarations WHERE node = nodes.id ORDER BY file LIMIT 1),
               subkind = (SELECT subkind FROM declarations WHERE node = nodes.id ORDER BY file LIMIT 1),
               file = (SELECT CASE WHEN located <> 0 THEN file END FROM declarations
                       WHERE node = nodes.id ORDER BY file LIMIT 1),
               summary = (SELECT summary FROM declarations
                          WHERE node = nodes.id AND summary IS NOT NULL ORDER BY file LIMIT 1),
               summary_file = (SELECT file FROM declarations
                          WHERE node = nodes.id AND summary IS NOT NULL ORDER BY file LIMIT 1)
             WHERE id = ?1 AND EXISTS (SELECT 1 FROM declarations WHERE node = nodes.id)";

/// Recalcule la ligne des nœuds encore déclarés comme projection de leurs déclarations (DEC-026) :
/// attributs et fichier de la déclaration de plus petit chemin, résumé de la déclaration de plus
/// petit chemin ayant un résumé. Les nœuds non déclarés sont ignorés.
fn refresh_nodes<S: AsRef<str>>(tx: &rusqlite::Transaction<'_>, ids: &[S]) -> Result<()> {
    let mut up = tx.prepare_cached(REFRESH_NODE).map_err(db_err)?;
    for id in ids {
        up.execute([id.as_ref()]).map_err(db_err)?;
        #[cfg(test)]
        PROJECTIONS.with(|p| {
            *p.borrow_mut().entry(id.as_ref().to_string()).or_insert(0) += 1;
        });
    }
    Ok(())
}

fn insert_nodes(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    nodes: &[Node],
    origin: &str,
    touched: &mut Touched,
) -> Result<()> {
    let mut ins = tx
        .prepare_cached("INSERT OR IGNORE INTO nodes(id, kind, qualified, short, qualified_rev) VALUES (?1, ?2, ?3, ?4, ?5)")
        .map_err(db_err)?;
    let mut decl = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO declarations(file, node, origin, short, subkind, located, summary, doc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(db_err)?;
    for n in nodes {
        // La doc n'existe que pour une déclaration d'analyse (DEC-180).
        let doc = if origin == "parse" {
            n.summary.as_deref()
        } else {
            None
        };
        if n.file.as_deref().is_some_and(|f| f != path) {
            return Err(Error::Message(format!(
                "le nœud {} n'appartient pas au fichier {path}",
                n.id
            )));
        }
        let inserted = ins
            .execute(params![
                n.id,
                n.kind.as_str(),
                n.qualified,
                n.short,
                reverse_qualified(&n.qualified)
            ])
            .map_err(db_err)?;
        if inserted > 0 && touched.track {
            touched.log.inserted.insert(n.id.clone());
        }
        decl.execute(params![
            path,
            n.id,
            origin,
            n.short,
            n.subkind.map(SubKind::as_str),
            n.file.is_some(),
            n.summary,
            doc
        ])
        .map_err(db_err)?;
        touched.insert(n.id.clone());
    }
    Ok(())
}

/// Insertion d'un nœud en base fraîche : le nœud absent est inséré avec ses attributs définitifs
/// (la projection de sa seule déclaration), le nœud déjà présent est noté pour projection.
fn insert_nodes_fresh(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    nodes: &[Node],
    docs: Option<&[Node]>,
    origin: &str,
    touched: &mut Touched,
) -> Result<()> {
    let mut ins = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO nodes(id, kind, qualified, short, file, subkind, summary, summary_file, qualified_rev)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        )
        .map_err(db_err)?;
    let mut decl = tx
        .prepare_cached(
            "INSERT OR IGNORE INTO declarations(file, node, origin, short, subkind, located, summary, doc)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        )
        .map_err(db_err)?;
    for (i, n) in nodes.iter().enumerate() {
        // La doc n'existe que pour une déclaration d'analyse (DEC-180) ; `docs` rend les nœuds
        // d'avant la fusion de l'enrichissement conservé, dans le même ordre.
        let doc = if origin == "parse" {
            docs.map_or(n.summary.as_deref(), |d| d[i].summary.as_deref())
        } else {
            None
        };
        if n.file.as_deref().is_some_and(|f| f != path) {
            return Err(Error::Message(format!(
                "le nœud {} n'appartient pas au fichier {path}",
                n.id
            )));
        }
        let inserted = ins
            .execute(params![
                n.id,
                n.kind.as_str(),
                n.qualified,
                n.short,
                n.file.as_deref().map(|_| path),
                n.subkind.map(SubKind::as_str),
                n.summary,
                n.summary.as_deref().map(|_| path),
                reverse_qualified(&n.qualified)
            ])
            .map_err(db_err)?;
        decl.execute(params![
            path,
            n.id,
            origin,
            n.short,
            n.subkind.map(SubKind::as_str),
            n.file.is_some(),
            n.summary,
            doc
        ])
        .map_err(db_err)?;
        if inserted == 0 {
            touched.insert(n.id.clone());
        }
    }
    Ok(())
}

fn insert_refs(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    refs: &[Ref],
    origin: &str,
    touched: &mut Touched,
) -> Result<()> {
    // Aucun lien `contains` n'est produit par des références : ils sont dérivés (DEC-077).
    if refs.iter().any(|r| r.kind == EdgeKind::Contains) {
        return Err(Error::Message(format!(
            "référence de genre contains refusée dans {path}"
        )));
    }
    // Contexte unique des références d'analyse du fichier (DEC-073) ; aucun pour l'origine `llm`.
    let context = refs.first().and_then(|r| r.context.as_deref());
    if origin == "llm" {
        if refs.iter().any(|r| r.context.is_some()) {
            return Err(Error::Message(format!(
                "référence d'enrichissement avec contexte d'imports dans {path}"
            )));
        }
    } else if refs.iter().any(|r| r.context.as_deref() != context) {
        return Err(Error::Message(format!(
            "références aux contextes d'imports différents dans {path}"
        )));
    }
    let mut insr = tx
        .prepare_cached(
            "INSERT INTO refs(source, file, kind, target_name, origin, target_key, target_head)
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7 WHERE EXISTS
               (SELECT 1 FROM declarations WHERE node = ?1 AND file = ?2)",
        )
        .map_err(db_err)?;
    for r in refs {
        let (key, head) = crate::resolve::name_keys(&r.target_name);
        let n = insr
            .execute(params![
                r.source,
                path,
                r.kind.as_str(),
                r.target_name,
                origin,
                key,
                head
            ])
            .map_err(db_err)?;
        if n == 0 {
            return Err(Error::Message(format!(
                "référence dont la source {} n'est pas déclarée dans {path}",
                r.source
            )));
        }
    }
    if touched.track && !refs.is_empty() {
        touched.log.files.insert(path.to_string());
    }
    if let Some(context) = context {
        tx.prepare_cached(
            "INSERT INTO file_contexts(file, context) VALUES (?1, ?2)
             ON CONFLICT(file) DO UPDATE SET context = excluded.context",
        )
        .map_err(db_err)?
        .execute(params![path, context])
        .map_err(db_err)?;
    }
    Ok(())
}

/// Retire les déclarations et références d'un fichier (d'une seule origine si `origin` est
/// donnée) et note les nœuds qu'il déclarait ; `finish_file` projette les nœuds partagés et
/// supprime ceux devenus orphelins (liens attachés compris). Les dépendances dérivées par la
/// résolution ne sont pas touchées.
fn release_file(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    origin: Option<&str>,
    touched: &mut Touched,
) -> Result<()> {
    // Les nœuds `dependency` dérivés (sans déclaration, DEC-020) ne sont nettoyés que par
    // `replace_derived_dependencies` ; seuls ceux que ce fichier déclarait suivent ses déclarations.
    let released: Vec<String> = {
        let mut st = tx
            .prepare_cached(
                "SELECT node FROM declarations WHERE file = ?1 AND (?2 IS NULL OR origin = ?2)",
            )
            .map_err(db_err)?;
        let rows = st
            .query_map(params![path, origin], |r| r.get::<_, String>(0))
            .map_err(db_err)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?
    };
    if touched.track {
        // Sources des références retirées, lues avant leur retrait (DEC-077 point 1).
        let mut st = tx
            .prepare_cached(
                "SELECT DISTINCT source FROM refs WHERE file = ?1 AND (?2 IS NULL OR origin = ?2)",
            )
            .map_err(db_err)?;
        let sources = st
            .query_map(params![path, origin], |r| r.get::<_, String>(0))
            .map_err(db_err)?
            .collect::<std::result::Result<Vec<_>, _>>()
            .map_err(db_err)?;
        if !sources.is_empty() {
            touched.log.files.insert(path.to_string());
            touched.log.removed_sources.extend(sources);
        }
    }
    tx.prepare_cached("DELETE FROM refs WHERE file = ?1 AND (?2 IS NULL OR origin = ?2)")
        .map_err(db_err)?
        .execute(params![path, origin])
        .map_err(db_err)?;
    // Le contexte d'imports est celui des références d'analyse : l'enrichissement n'y touche pas.
    if origin != Some("llm") {
        tx.prepare_cached("DELETE FROM file_contexts WHERE file = ?1")
            .map_err(db_err)?
            .execute([path])
            .map_err(db_err)?;
    }
    tx.prepare_cached("DELETE FROM declarations WHERE file = ?1 AND (?2 IS NULL OR origin = ?2)")
        .map_err(db_err)?
        .execute(params![path, origin])
        .map_err(db_err)?;
    touched.extend(released);
    Ok(())
}

/// Entrée d'enrichissement conservée (DEC-062), sans son contenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrichmentEntry {
    pub content_hash: String,
    pub model: String,
    pub prompt_version: u32,
    pub language: String,
}

/// Format courant de la charge utile des enrichissements conservés ; à incrémenter à chaque
/// changement de forme de `Payload` (DEC-114).
const PAYLOAD_VERSION: u32 = 1;

/// Bilan de l'écriture de structures : enrichissements conservés réappliqués et entrées
/// conservées illisibles écartées (DEC-114).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WrittenStructures {
    pub reapplied: usize,
    pub unreadable: usize,
    /// Résumés conservés écartés faute de nœud déclaré (REQ-289).
    pub discarded: usize,
}

impl WrittenStructures {
    fn add(&mut self, other: Kept) {
        self.reapplied += usize::from(other.reapplied);
        self.unreadable += usize::from(other.unreadable);
        self.discarded += other.discarded;
    }
}

/// Issue de la relecture de l'enrichissement conservé d'un fichier.
enum KeptEnrichment {
    Absent,
    Readable {
        payload: Payload,
        /// Ligne de l'entrée et empreinte de ses nœuds (`None` : entrée marquée).
        rowid: i64,
        nodes_hash: Option<String>,
    },
    /// Entrée de même empreinte qui ne se lit plus : supprimée et comptée.
    Unreadable,
}

/// Effet de la relecture sur un fichier écrit.
#[derive(Clone, Copy)]
struct Kept {
    reapplied: bool,
    unreadable: bool,
    discarded: usize,
}

/// Nœuds déclarés par un fichier : tous les identifiants, et ceux que l'enrichissement demanderait.
struct FileNodes {
    declared: std::collections::HashSet<String>,
    enrichable: Vec<String>,
}

/// Identifiants enrichissables d'un fichier écrit en base : déclarations d'analyse sans doc,
/// hors `package:` et `key:` (règle de `nodes_by_file`), triés (DEC-222).
fn enrichable_ids(tx: &rusqlite::Transaction<'_>, path: &str) -> Result<Vec<String>> {
    let mut st = tx
        .prepare_cached(
            "SELECT node FROM declarations WHERE file = ?1 AND origin = 'parse' AND doc IS NULL
             AND node NOT LIKE 'package:%' AND node NOT LIKE 'key:%' ORDER BY node",
        )
        .map_err(db_err)?;
    let rows = st
        .query_map([path], |r| r.get::<_, String>(0))
        .map_err(db_err)?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(db_err)
}

/// Empreinte (blake3, hexadécimale) d'une liste triée d'identifiants, un par ligne (DEC-222).
fn nodes_hash_of(ids: &[String]) -> String {
    blake3::hash(ids.join("\n").as_bytes()).to_hex().to_string()
}

#[derive(Serialize, Deserialize)]
struct PayloadConcept {
    name: String,
    summary: Option<String>,
}

#[derive(Serialize, Deserialize)]
struct PayloadRef {
    source: String,
    kind: String,
    target: String,
}

#[derive(Serialize, Deserialize)]
struct Payload {
    /// Numéro de format ; absent (0) = format des versions 0.18.0 à 0.23.2 (DEC-114).
    #[serde(default)]
    v: u32,
    summaries: Vec<(String, String)>,
    concepts: Vec<PayloadConcept>,
    refs: Vec<PayloadRef>,
}

/// Remplace la part LLM d'un fichier : déclarations et références `llm`, résumés, concepts.
fn apply_enrichment_tx(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    summaries: &[(String, String)],
    concept_nodes: &[Node],
    refs: &[Ref],
    touched: &mut Touched,
) -> Result<()> {
    clear_summaries(tx, path, touched)?;
    release_file(tx, path, Some("llm"), touched)?;
    insert_nodes(tx, path, concept_nodes, "llm", touched)?;
    for (id, text) in summaries {
        let n = tx
            .prepare_cached("UPDATE declarations SET summary = ?2 WHERE node = ?1 AND file = ?3")
            .map_err(db_err)?
            .execute(params![id, text, path])
            .map_err(db_err)?;
        if n == 0 {
            return Err(Error::Message(format!(
                "résumé pour le nœud {id}, non déclaré dans {path}"
            )));
        }
    }
    insert_refs(tx, path, refs, "llm", touched)
}

/// Liste JSON de noms de modèle, pour `json_each` (REQ-277).
fn names_json(names: &[String]) -> String {
    serde_json::to_string(names).unwrap_or_else(|_| "[]".to_string())
}

/// Noms équivalents du modèle effectif lus dans `meta` : la liste enregistrée, sinon le modèle
/// seul (REQ-277).
const NAMES_SQL: &str = "COALESCE((SELECT value FROM meta WHERE key = 'enrich_model_aliases'),
                json_array((SELECT value FROM meta WHERE key = 'enrich_model')))";

/// Choisit parmi les entrées d'un chemin pour un contenu : celle de la clé actuelle
/// (`meta.enrich_model`, `meta.enrich_language`, version du prompt du chemin), sinon la dernière
/// utilisée (DEC-190). Rend le `rowid` et la charge utile.
fn pick_entry(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    hash: &str,
    versions: &PromptVersions,
) -> Result<Option<(i64, String)>> {
    match tx
        .prepare_cached(&format!(
            "SELECT e.rowid, e.payload FROM enrichments e
             WHERE e.path = ?1 AND e.content_hash = ?2
             ORDER BY (e.model IN (SELECT value FROM json_each({NAMES_SQL}))
                       AND e.language IS (SELECT value FROM meta WHERE key = 'enrich_language')
                       AND e.prompt_version = ?3) DESC,
                      e.used_at DESC, e.rowid DESC
             LIMIT 1"
        ))
        .map_err(db_err)?
        .query_row(params![path, hash, versions.of_path(path)], |r| {
            Ok((r.get(0)?, r.get(1)?))
        }) {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(db_err(e)),
    }
}

/// Entrée d'un fichier indexé source d'une copie (REQ-292) : seule celle de la clé actuelle (modèle
/// par `NAMES_SQL`, langue de `meta`, version du prompt) et non marquée compte.
fn pick_current_entry(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    hash: &str,
    version: u32,
) -> Result<Option<(i64, String)>> {
    match tx
        .prepare_cached(&format!(
            "SELECT e.rowid, e.payload FROM enrichments e
             WHERE e.path = ?1 AND e.content_hash = ?2 AND e.prompt_version = ?3
               AND e.model IN (SELECT value FROM json_each({NAMES_SQL}))
               AND ((SELECT value FROM meta WHERE key = 'enrich_language') IS NULL
                    OR e.language = (SELECT value FROM meta WHERE key = 'enrich_language'))
               AND e.nodes_hash IS NOT NULL
             ORDER BY e.used_at DESC, e.rowid DESC
             LIMIT 1"
        ))
        .map_err(db_err)?
        .query_row(params![path, hash, version], |r| Ok((r.get(0)?, r.get(1)?)))
    {
        Ok(v) => Ok(Some(v)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(db_err(e)),
    }
}

/// Lit l'enrichissement conservé d'un fichier dont la structure vient d'être écrite : parmi les
/// entrées de son contenu, celle de la clé actuelle, sinon la dernière utilisée. Lisible, elle est
/// réappliquée et marquée utilisée ; illisible, elle seule est supprimée et signalée (DEC-114).
/// Aucune entrée pour ce contenu : reprise d'une orpheline (REQ-257).
fn load_kept_enrichment(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    orphans: &Orphans,
    versions: &PromptVersions,
    declared: impl FnOnce() -> Result<FileNodes>,
) -> Result<KeptEnrichment> {
    let file_hash: String = tx
        .prepare_cached("SELECT hash FROM files WHERE path = ?1")
        .map_err(db_err)?
        .query_row([path], |r| r.get(0))
        .map_err(db_err)?;
    let Some((rowid, json)) = pick_entry(tx, path, &file_hash, versions)? else {
        return adopt_orphan(tx, path, &file_hash, orphans, versions, declared);
    };
    match serde_json::from_str::<Payload>(&json) {
        Ok(p) if p.v <= PAYLOAD_VERSION => {
            tx.prepare_cached("UPDATE enrichments SET used_at = ?2 WHERE rowid = ?1")
                .map_err(db_err)?
                .execute(params![rowid, now_ms()])
                .map_err(db_err)?;
            let nodes_hash: Option<String> = tx
                .prepare_cached("SELECT nodes_hash FROM enrichments WHERE rowid = ?1")
                .map_err(db_err)?
                .query_row([rowid], |r| r.get(0))
                .map_err(db_err)?;
            Ok(KeptEnrichment::Readable {
                payload: p,
                rowid,
                nodes_hash,
            })
        }
        _ => {
            tx.prepare_cached("DELETE FROM enrichments WHERE rowid = ?1")
                .map_err(db_err)?
                .execute([rowid])
                .map_err(db_err)?;
            Ok(KeptEnrichment::Unreadable)
        }
    }
}

/// Identifiant de nœud d'un fichier renommé : réécrit ce qui dérive de l'ancien chemin, par les
/// fonctions des analyseurs (REQ-257). Les types sans identifiant tiré du chemin sont inchangés.
pub(crate) fn rewrite_node_id(old: &str, new: &str, file_type: FileType, id: &str) -> String {
    let Some((kind, qualified)) = id.split_once(':') else {
        return id.to_string();
    };
    let (old_name, new_name, sep) = match file_type {
        FileType::Markdown | FileType::Sql | FileType::Xml | FileType::Json | FileType::Yaml => (
            crate::parse::data::doc_path(Path::new(old)),
            crate::parse::data::doc_path(Path::new(new)),
            '#',
        ),
        FileType::JavaScript | FileType::TypeScript => (
            crate::parse::js::module_name(Path::new(old)).0,
            crate::parse::js::module_name(Path::new(new)).0,
            '.',
        ),
        _ => return id.to_string(),
    };
    if qualified == old_name {
        return format!("{kind}:{new_name}");
    }
    match qualified
        .strip_prefix(old_name.as_str())
        .and_then(|rest| rest.strip_prefix(sep))
    {
        Some(rest) => format!("{kind}:{new_name}{sep}{rest}"),
        None => id.to_string(),
    }
}

/// Charge utile d'une entrée orpheline réécrite pour `new`, si tous les identifiants réécrits
/// (résumés et sources des références) sont déclarés par le nouveau fichier.
fn rewritten_payload(
    mut p: Payload,
    old: &str,
    new: &str,
    file_type: FileType,
    declared: &std::collections::HashSet<String>,
) -> Option<Payload> {
    for (id, _) in &mut p.summaries {
        *id = rewrite_node_id(old, new, file_type, id);
    }
    for r in &mut p.refs {
        r.source = rewrite_node_id(old, new, file_type, &r.source);
    }
    let all_declared = p.summaries.iter().all(|(id, _)| declared.contains(id))
        && p.refs.iter().all(|r| declared.contains(&r.source));
    all_declared.then_some(p)
}

/// Reprise (REQ-257) : un fichier sans entrée pour son chemin reprend l'entrée orpheline de même
/// empreinte et de même type, la première par ordre des chemins qui convient ; sans orpheline, copie
/// l'entrée courante d'un fichier indexé de même contenu (REQ-292). L'entrée du
/// nouveau chemin est insérée ; l'appelant la traite ensuite comme un enrichissement conservé.
fn adopt_orphan(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    file_hash: &str,
    orphans: &Orphans,
    versions: &PromptVersions,
    declared: impl FnOnce() -> Result<FileNodes>,
) -> Result<KeptEnrichment> {
    if orphans.is_empty() {
        return Ok(KeptEnrichment::Absent);
    }
    let Some(file_type) = FileType::of(path) else {
        return Ok(KeptEnrichment::Absent);
    };
    let Some(candidates) = orphans.get(file_hash) else {
        return Ok(KeptEnrichment::Absent);
    };
    let FileNodes {
        declared,
        enrichable,
    } = declared()?;
    let current_hash = nodes_hash_of(&enrichable);
    for (old, indexed) in candidates {
        if old == path || FileType::of(old) != Some(file_type) {
            continue;
        }
        let picked = if *indexed {
            pick_current_entry(tx, old, file_hash, versions.of_path(path))?
        } else {
            // Mêmes règles de choix que pour un chemin indexé, parmi les entrées de l'orpheline.
            pick_entry(tx, old, file_hash, versions)?
        };
        let Some((rowid, json)) = picked else {
            continue;
        };
        let (model, version, language, served): (String, i64, String, Option<String>) = tx
            .prepare_cached(
                "SELECT model, prompt_version, language, served_model FROM enrichments WHERE rowid = ?1",
            )
            .map_err(db_err)?
            .query_row([rowid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .map_err(db_err)?;
        let Ok(payload) = serde_json::from_str::<Payload>(&json) else {
            continue;
        };
        if payload.v > PAYLOAD_VERSION {
            continue;
        }
        let Some(payload) = rewritten_payload(payload, old, path, file_type, &declared) else {
            continue;
        };
        let json = serde_json::to_string(&payload)
            .map_err(|e| Error::Message(format!("enrichissement repris non sérialisable : {e}")))?;
        let nodes_hash = &current_hash;
        tx.prepare_cached(
            "INSERT INTO enrichments(path, content_hash, model, prompt_version, payload, language, used_at, served_model, nodes_hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(path, content_hash, model, prompt_version, language)
             DO UPDATE SET payload = excluded.payload, used_at = excluded.used_at,
                           served_model = excluded.served_model, nodes_hash = excluded.nodes_hash",
        )
        .map_err(db_err)?
        .execute(params![
            path,
            file_hash,
            model,
            version,
            json,
            language,
            now_ms(),
            served,
            nodes_hash
        ])
        .map_err(db_err)?;
        return Ok(KeptEnrichment::Readable {
            payload,
            rowid: 0,
            nodes_hash: Some(current_hash),
        });
    }
    Ok(KeptEnrichment::Absent)
}

/// Éléments de l'enrichissement conservé qui ont un nœud correspondant : résumés, concepts,
/// références, et nombre de résumés écartés (REQ-289 ; concepts et références écartés non comptés).
fn filter_payload(
    payload: Payload,
    declared: &std::collections::HashSet<String>,
) -> FilteredPayload {
    let total = payload.summaries.len();
    let summaries: Vec<(String, String)> = payload
        .summaries
        .into_iter()
        .filter(|(id, _)| declared.contains(id))
        .collect();
    let discarded = total - summaries.len();
    let mut refs = Vec::new();
    let mut kept: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut with_refs: std::collections::HashSet<String> = std::collections::HashSet::new();
    for r in payload.refs {
        with_refs.insert(r.target.clone());
        let Ok(kind) = EdgeKind::parse(&r.kind) else {
            continue;
        };
        // Un enrichissement conservé ne peut pas porter de lien `contains` (DEC-077).
        if kind == EdgeKind::Contains {
            continue;
        }
        if declared.contains(&r.source) {
            kept.insert(r.target.clone());
            refs.push(Ref {
                source: r.source,
                kind,
                target_name: r.target,
                context: None,
            });
        }
    }
    let concepts: Vec<Node> = payload
        .concepts
        .iter()
        .filter(|c| !with_refs.contains(&c.name) || kept.contains(&c.name))
        .map(|c| {
            Node::new(
                NodeKind::Concept,
                &c.name,
                &c.name,
                None,
                None,
                c.summary.as_deref(),
            )
        })
        .collect();
    (summaries, concepts, refs, discarded)
}

/// Résumés, concepts, références gardés, et nombre de résumés écartés.
type FilteredPayload = (Vec<(String, String)>, Vec<Node>, Vec<Ref>, usize);

/// Réapplique l'enrichissement conservé d'un fichier dont la structure vient d'être écrite si
/// une entrée a l'empreinte de contenu du fichier. Les éléments sans nœud correspondant sont écartés en silence.
fn reapply_enrichment(
    tx: &rusqlite::Transaction<'_>,
    path: &str,
    orphans: &Orphans,
    versions: &PromptVersions,
    touched: &mut Touched,
) -> Result<Kept> {
    let nodes = || {
        Ok::<_, Error>(FileNodes {
            declared: declared_by(tx, path)?.into_iter().collect(),
            enrichable: enrichable_ids(tx, path)?,
        })
    };
    let (payload, rowid, stored_hash) =
        match load_kept_enrichment(tx, path, orphans, versions, nodes)? {
            KeptEnrichment::Readable {
                payload,
                rowid,
                nodes_hash,
            } => (payload, rowid, nodes_hash),
            other => return Ok(Kept::without_payload(&other)),
        };
    let declared: std::collections::HashSet<String> = declared_by(tx, path)?.into_iter().collect();
    let enrichable = enrichable_ids(tx, path)?;
    let (summaries, concepts, refs, discarded) = filter_payload(payload, &declared);
    mark_if_missing(tx, rowid, stored_hash.as_deref(), &enrichable, &summaries)?;
    apply_enrichment_tx(tx, path, &summaries, &concepts, &refs, touched)?;
    Ok(Kept {
        reapplied: true,
        unreadable: false,
        discarded,
    })
}

impl Kept {
    fn without_payload(outcome: &KeptEnrichment) -> Kept {
        Kept {
            reapplied: false,
            unreadable: matches!(outcome, KeptEnrichment::Unreadable),
            discarded: 0,
        }
    }
}

/// Marque l'entrée réappliquée « delta à faire » (`nodes_hash` NULL, DEC-222) si un nœud
/// enrichissable n'a pas de résumé gardé et que la liste des nœuds a changé depuis l'essai.
fn mark_if_missing(
    tx: &rusqlite::Transaction<'_>,
    rowid: i64,
    stored_hash: Option<&str>,
    enrichable: &[String],
    kept: &[(String, String)],
) -> Result<()> {
    let missing = enrichable
        .iter()
        .any(|id| !kept.iter().any(|(k, _)| k == id));
    if missing && stored_hash != Some(nodes_hash_of(enrichable).as_str()) {
        tx.prepare_cached("UPDATE enrichments SET nodes_hash = NULL WHERE rowid = ?1")
            .map_err(db_err)?
            .execute([rowid])
            .map_err(db_err)?;
    }
    Ok(())
}

/// Écriture de la structure d'un fichier pas encore écrit sur une base fraîche (DEC-075) : rien
/// à libérer ni à effacer ; l'enrichissement conservé est fusionné dans les enregistrements avant
/// leur insertion. Renvoie ce qu'est devenu l'enrichissement conservé du fichier.
fn write_structure_fresh(
    tx: &rusqlite::Transaction<'_>,
    p: &PreparedStructure,
    orphans: &Orphans,
    versions: &PromptVersions,
) -> Result<Kept> {
    let path = p.path.as_str();
    // Base fraîche : le journal n'est pas tenu (DEC-077 point 1).
    let mut touched = Touched::new(false);
    let mut merged: Option<Vec<Node>> = None;
    let mut kept: Option<(Vec<Node>, Vec<Ref>)> = None;
    let declared: std::collections::HashSet<String> =
        p.nodes.iter().map(|n| n.id.clone()).collect();
    // Nœuds enrichissables : sans doc, hors `package:` et `key:`, triés, sans doublon.
    let mut enrichable: Vec<String> = p
        .nodes
        .iter()
        .filter(|n| {
            n.summary.is_none() && !n.id.starts_with("package:") && !n.id.starts_with("key:")
        })
        .map(|n| n.id.clone())
        .collect();
    enrichable.sort();
    enrichable.dedup();
    let loaded = load_kept_enrichment(tx, path, orphans, versions, || {
        Ok(FileNodes {
            declared: declared.clone(),
            enrichable: enrichable.clone(),
        })
    })?;
    let unreadable = matches!(loaded, KeptEnrichment::Unreadable);
    let mut discarded = 0;
    if let KeptEnrichment::Readable {
        payload,
        rowid,
        nodes_hash,
    } = loaded
    {
        let (summaries, concepts, llm_refs, dropped) = filter_payload(payload, &declared);
        discarded = dropped;
        mark_if_missing(tx, rowid, nodes_hash.as_deref(), &enrichable, &summaries)?;
        // Les résumés du fichier sont effacés puis remplacés par ceux de l'enrichissement.
        let mut parse_nodes = p.nodes.clone();
        // Un nœud sans résumé dans l'enrichissement garde sa doc (DEC-180).
        for (id, text) in &summaries {
            for n in parse_nodes.iter_mut().filter(|n| n.id == *id) {
                n.summary = Some(text.clone());
            }
        }
        merged = Some(parse_nodes);
        kept = Some((concepts, llm_refs));
    }
    insert_nodes_fresh(
        tx,
        path,
        merged.as_deref().unwrap_or(&p.nodes),
        Some(&p.nodes),
        "parse",
        &mut touched,
    )?;
    insert_prepared_refs(tx, p, &mut touched)?;
    tx.prepare_cached("UPDATE files SET state = 'indexed' WHERE path = ?1")
        .map_err(db_err)?
        .execute([path])
        .map_err(db_err)?;
    let reapplied = kept.is_some();
    if let Some((concepts, llm_refs)) = kept {
        insert_nodes_fresh(tx, path, &concepts, None, "llm", &mut touched)?;
        insert_refs(tx, path, &llm_refs, "llm", &mut touched)?;
    }
    let ids: Vec<&String> = touched.ids.iter().collect();
    refresh_nodes(tx, &ids)?;
    Ok(Kept {
        reapplied,
        unreadable,
        discarded,
    })
}

/// Insère les références d'analyse d'une structure préparée : sources déclarées, clé et tête
/// calculées, contexte unique contrôlé par la préparation (aucune sous-requête, DEC-086).
fn insert_prepared_refs(
    tx: &rusqlite::Transaction<'_>,
    p: &PreparedStructure,
    touched: &mut Touched,
) -> Result<()> {
    let path = p.path.as_str();
    {
        let mut insr = tx
            .prepare_cached(
                "INSERT INTO refs(source, file, kind, target_name, origin, target_key, target_head)
                 VALUES (?1, ?2, ?3, ?4, 'parse', ?5, ?6)",
            )
            .map_err(db_err)?;
        for r in &p.refs {
            insr.execute(params![
                r.source,
                path,
                r.kind.as_str(),
                r.target_name,
                r.key,
                r.head
            ])
            .map_err(db_err)?;
        }
    }
    if touched.track && !p.refs.is_empty() {
        touched.log.files.insert(path.to_string());
    }
    if let Some(context) = p.context.as_deref() {
        tx.prepare_cached(
            "INSERT INTO file_contexts(file, context) VALUES (?1, ?2)
             ON CONFLICT(file) DO UPDATE SET context = excluded.context",
        )
        .map_err(db_err)?
        .execute(params![path, context])
        .map_err(db_err)?;
    }
    Ok(())
}

fn version_error(v: i32) -> Error {
    Error::Message(format!(
        "version de schéma du graphe non prise en charge ({v}, attendue {SCHEMA_VERSION}) : relancez `nephila build`"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{node_id, parse_node_id};
    use tempfile::tempdir;

    #[test]
    fn req296_ac2_sqlite_embarque_corrige() {
        assert!(rusqlite::version_number() >= 3_054_000);
    }

    fn file(path: &str) -> FileRecord {
        FileRecord {
            path: path.into(),
            hash: "h".into(),
            size: 3,
            mtime: 7,
            recorded_at: 0,
            state: FileState::Indexed,
        }
    }

    fn ty(q: &str, f: &str) -> Node {
        Node::new(
            NodeKind::Type,
            q,
            q.rsplit('.').next().unwrap(),
            Some(f),
            Some(SubKind::Class),
            None,
        )
    }

    /// Identifiants des nœuds que `MATCH` rend pour un mot, triés ; vérifie d'abord l'intégrité.
    fn fts_ids(st: &Store, word: &str) -> Vec<String> {
        st.conn
            .execute(
                "INSERT INTO nodes_fts(nodes_fts, rank) VALUES('integrity-check', 1)",
                [],
            )
            .unwrap();
        let mut q = st
            .conn
            .prepare("SELECT n.id FROM nodes_fts JOIN nodes n ON n.rowid = nodes_fts.rowid WHERE nodes_fts MATCH ?1 ORDER BY n.id")
            .unwrap();
        let ids = q
            .query_map([format!("\"{word}\"")], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        ids
    }

    #[test]
    fn req284_ac1_text_index_follows_every_write_path() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let sql: String = st
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'nodes_fts'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(sql.contains("content='nodes'"), "{sql}");
        assert!(sql.contains("unicode61 remove_diacritics 2"), "{sql}");
        assert!(st.has_text_index());
        // Nœuds écrits.
        st.insert_pending_files(&[file("A.java"), file("B.java")])
            .unwrap();
        let a = ty("com.acme.OrderService", "A.java");
        let b = ty("com.acme.École", "B.java");
        st.replace_structure("A.java", std::slice::from_ref(&a), &[])
            .unwrap();
        st.replace_structure("B.java", std::slice::from_ref(&b), &[])
            .unwrap();
        assert_eq!(fts_ids(&st, "orderservice"), std::slice::from_ref(&a.id));
        assert_eq!(fts_ids(&st, "ecole"), std::slice::from_ref(&b.id));
        assert_eq!(fts_ids(&st, "acme").len(), 2);
        // Résumé posé par un enrichissement.
        let apply = |st: &mut Store, id: &str, text: &str| {
            st.apply_enrichment(
                "A.java",
                "h",
                "m",
                "français",
                &[(id.to_string(), text.to_string())],
                &[],
                &[],
            )
            .unwrap()
        };
        apply(&mut st, &a.id, "Calcule le total");
        assert_eq!(fts_ids(&st, "total"), std::slice::from_ref(&a.id));
        assert_eq!(st.text_scores("total").unwrap().len(), 1);
        // Résumé changé : l'ancien mot ne rend plus le nœud.
        apply(&mut st, &a.id, "Valide la remise");
        assert!(fts_ids(&st, "total").is_empty());
        assert_eq!(fts_ids(&st, "remise"), std::slice::from_ref(&a.id));
        // Résumé effacé.
        apply(&mut st, &a.id, "");
        assert!(fts_ids(&st, "remise").is_empty());
        apply(&mut st, &a.id, "Valide la remise");
        // Fichier supprimé (nœuds retirés).
        assert!(st.remove_file("A.java").unwrap());
        assert!(fts_ids(&st, "remise").is_empty());
        assert!(fts_ids(&st, "orderservice").is_empty());
        assert_eq!(fts_ids(&st, "ecole"), std::slice::from_ref(&b.id));
        // Nœud supprimé directement.
        st.conn
            .execute("DELETE FROM nodes WHERE id = ?1", [&b.id])
            .unwrap();
        assert!(fts_ids(&st, "ecole").is_empty());
        // Réinitialisation de `build`.
        st.insert_pending_files(&[file("C.java")]).unwrap();
        let c = ty("Zed", "C.java");
        st.replace_structure("C.java", std::slice::from_ref(&c), &[])
            .unwrap();
        assert_eq!(fts_ids(&st, "zed"), std::slice::from_ref(&c.id));
        st.reset().unwrap();
        assert!(fts_ids(&st, "zed").is_empty());
        // Requête vide : aucune erreur, aucun score.
        assert!(st.text_scores("").unwrap().is_empty());
    }

    #[test]
    fn req280_ac2_file_degrees() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let core = ty("Core", "src/Core.java");
        let m1 = Node::new(
            NodeKind::Method,
            "Core.a",
            "a",
            Some("src/Core.java"),
            None,
            None,
        );
        let m2 = Node::new(
            NodeKind::Method,
            "Core.b",
            "b",
            Some("src/Core.java"),
            None,
            None,
        );
        let b = ty("Beta", "src/Beta.java");
        let g = ty("Gamma", "src/Gamma.java");
        let o = ty("Other", "src/Other.java");
        let alpha = ty("Alpha", "src/Alpha.java");
        let pkg = Node::new(NodeKind::Package, "p", "p", None, None, None);
        let paths = ["Core", "Beta", "Gamma", "Other", "Alpha", "P"]
            .map(|n| file(&format!("src/{n}.java")));
        st.insert_pending_files(&paths).unwrap();
        st.replace_file(
            "src/Core.java",
            &[core.clone(), m1.clone(), m2.clone()],
            &[],
        )
        .unwrap();
        st.replace_file("src/Beta.java", std::slice::from_ref(&b), &[])
            .unwrap();
        st.replace_file("src/Gamma.java", std::slice::from_ref(&g), &[])
            .unwrap();
        st.replace_file("src/Other.java", std::slice::from_ref(&o), &[])
            .unwrap();
        st.replace_file("src/Alpha.java", std::slice::from_ref(&alpha), &[])
            .unwrap();
        st.replace_file("src/P.java", std::slice::from_ref(&pkg), &[])
            .unwrap();
        let e = |s: &Node, t: &Node, kind| Edge {
            source: s.id.clone(),
            target: t.id.clone(),
            kind,
        };
        st.replace_edges(&[
            e(&b, &core, EdgeKind::Extends),
            e(&g, &core, EdgeKind::Extends),
            e(&core, &o, EdgeKind::Calls),
            e(&core, &m1, EdgeKind::Contains),
            e(&core, &m2, EdgeKind::Contains),
            e(&pkg, &core, EdgeKind::Contains),
            e(&pkg, &o, EdgeKind::Imports),
        ])
        .unwrap();
        let d = st.file_degrees().unwrap();
        assert_eq!(d.get("src/Core.java"), Some(&3));
        assert_eq!(d.get("src/Alpha.java").copied().unwrap_or(0), 0);
        assert_eq!(d.get("src/Beta.java"), Some(&1));
        assert_eq!(d.get("src/Other.java"), Some(&2));
        assert_eq!(d.get("src/P.java").copied().unwrap_or(0), 0);
    }

    #[test]
    fn req005_ac1_node_kinds() {
        let names: Vec<_> = NodeKind::ALL.iter().map(|k| k.as_str()).collect();
        assert_eq!(
            names,
            [
                "module",
                "dependency",
                "package",
                "type",
                "method",
                "document",
                "section",
                "concept",
                "table",
                "key"
            ]
        );
        for k in NodeKind::ALL {
            assert_eq!(NodeKind::parse(k.as_str()).unwrap(), *k);
        }
        assert!(NodeKind::parse("bogus").is_err());
        assert_eq!(
            node_id(NodeKind::Type, "com.acme.OrderService"),
            "type:com.acme.OrderService"
        );
        let (k, q) = parse_node_id("method:com.acme.OrderService.place").unwrap();
        assert_eq!((k, q), (NodeKind::Method, "com.acme.OrderService.place"));
        assert!(parse_node_id("sansgenre").is_err());
    }

    #[test]
    fn req005_ac2_edge_kinds_and_rules() {
        use EdgeKind as E;
        use NodeKind as N;
        assert_eq!(EdgeKind::ALL.len(), 9);
        assert!(E::DependsOn.allows(N::Module, N::Dependency));
        assert!(E::DependsOn.allows(N::Module, N::Module));
        assert!(!E::DependsOn.allows(N::Type, N::Module));
        assert!(E::Imports.allows(N::Type, N::Type));
        assert!(E::Extends.allows(N::Type, N::Type));
        assert!(E::Implements.allows(N::Type, N::Type));
        assert!(E::Contains.allows(N::Type, N::Method));
        assert!(E::Contains.allows(N::Package, N::Type));
        assert!(E::Contains.allows(N::Module, N::Package));
        assert!(E::Contains.allows(N::Document, N::Section));
        assert!(!E::Contains.allows(N::Method, N::Type));
        assert!(E::LinksTo.allows(N::Document, N::Document));
        assert!(E::Mentions.allows(N::Section, N::Type));
        assert!(E::Mentions.allows(N::Section, N::Concept));
        assert!(!E::Mentions.allows(N::Section, N::Section));
        // AC-005-2 (2026-10-17) : document de données et key → nœud de code, section → table.
        assert!(E::Mentions.allows(N::Document, N::Type));
        assert!(E::Mentions.allows(N::Document, N::Method));
        assert!(E::Mentions.allows(N::Key, N::Type));
        assert!(E::Mentions.allows(N::Section, N::Table));
        assert!(!E::Mentions.allows(N::Document, N::Table));
        assert!(!E::Mentions.allows(N::Document, N::Concept));
        assert!(!E::Mentions.allows(N::Key, N::Key));
        assert!(!E::Mentions.allows(N::Table, N::Type));
        assert!(E::Contains.allows(N::Document, N::Table));
        assert!(E::Contains.allows(N::Document, N::Key));
        assert!(!E::Contains.allows(N::Section, N::Key));
        assert!(!E::Contains.allows(N::Table, N::Key));
        assert!(E::References.allows(N::Table, N::Table));
        // Module ES (AC-005-2) : package -> type|method.
        assert!(E::Imports.allows(N::Package, N::Type));
        assert!(E::Imports.allows(N::Package, N::Method));
        assert!(!E::Imports.allows(N::Package, N::Package));
        assert!(!E::Imports.allows(N::Method, N::Type));
        assert!(!E::Extends.allows(N::Package, N::Type));
        assert!(E::Contains.allows(N::Package, N::Method));
        assert!(!E::Contains.allows(N::Method, N::Package));
        assert!(!E::References.allows(N::Table, N::Type));
        assert!(!E::References.allows(N::Type, N::Table));
        assert!(E::Calls.allows(N::Method, N::Method));
        assert!(!E::Calls.allows(N::Type, N::Method));
    }

    #[test]
    fn req005_ac1_genres_table_et_key() {
        assert_eq!(NodeKind::parse("table").unwrap(), NodeKind::Table);
        assert_eq!(NodeKind::parse("key").unwrap(), NodeKind::Key);
        assert!(!NodeKind::Table.is_code() && !NodeKind::Key.is_code());
        assert_eq!(NodeKind::ALL.len(), 10);
    }

    #[test]
    fn req005_ac4_subkinds_donnees() {
        for s in ["table", "view", "sql", "xml", "json", "yaml"] {
            assert_eq!(SubKind::parse(s).unwrap().as_str(), s);
        }
    }

    #[test]
    fn req005_ac4_subkinds() {
        for s in [
            "class",
            "interface",
            "enum",
            "record",
            "annotation",
            "object",
            "trait",
            "alias",
        ] {
            assert_eq!(SubKind::parse(s).unwrap().as_str(), s);
        }
        assert!(SubKind::parse("struct").is_err());
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("A.scala")]).unwrap();
        let mut n = ty("a.T", "A.scala");
        n.subkind = Some(SubKind::Trait);
        st.replace_file("A.scala", std::slice::from_ref(&n), &[])
            .unwrap();
        assert_eq!(st.nodes().unwrap(), vec![n]);
    }

    #[test]
    fn req009_ac2_db_under_nephila_only_wal_and_version() {
        let dir = tempdir().unwrap();
        let st = Store::open_or_create(dir.path()).unwrap();
        assert!(dir.path().join(".nephila/graph.db").is_file());
        assert_eq!(st.journal_mode().unwrap(), "wal");
        assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION);
        drop(st);
        let top: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(top, [".nephila"]);
        // Réouverture d'une base existante.
        Store::open_or_create(dir.path()).unwrap();
    }

    #[test]
    fn req009_ac4_readonly_missing_creates_nothing() {
        let dir = tempdir().unwrap();
        let err = Store::open_readonly(dir.path()).err().unwrap();
        assert!(err.to_string().contains("nephila build"), "{err}");
        assert!(!dir.path().join(".nephila").exists());
    }

    #[test]
    fn readonly_reads_and_refuses_writes() {
        let dir = tempdir().unwrap();
        let mut w = Store::open_or_create(dir.path()).unwrap();
        w.insert_pending_files(&[file("a.md")]).unwrap();
        let mut r = Store::open_readonly(dir.path()).unwrap();
        assert_eq!(r.files().unwrap().len(), 1);
        assert!(r.reset().is_err());
        assert!(r.insert_pending_files(&[file("b.md")]).is_err());
    }

    #[test]
    fn older_schema_version_is_recreated_for_build() {
        let dir = tempdir().unwrap();
        drop(Store::open_or_create(dir.path()).unwrap());
        let c = Connection::open(db_path(dir.path())).unwrap();
        c.execute_batch("DROP TABLE summary; CREATE TABLE summary(x); PRAGMA user_version = 1;")
            .unwrap();
        drop(c);
        assert!(Store::open_readonly(dir.path()).is_err());
        let st = Store::open_or_create(dir.path()).unwrap();
        drop(st);
        assert!(Store::open_readonly(dir.path()).is_ok());
    }

    #[test]
    fn unsupported_schema_version_is_rejected() {
        let dir = tempdir().unwrap();
        drop(Store::open_or_create(dir.path()).unwrap());
        let c = Connection::open(db_path(dir.path())).unwrap();
        c.pragma_update(None, "user_version", 99).unwrap();
        drop(c);
        assert!(Store::open_or_create(dir.path()).is_err());
        assert!(Store::open_readonly(dir.path()).is_err());
    }

    #[test]
    fn pending_files_then_replace_marks_indexed() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.java"), file("b.java")])
            .unwrap();
        assert!(st
            .files()
            .unwrap()
            .iter()
            .all(|f| f.state == FileState::Pending));
        let n = ty("p.A", "a.java");
        let r = Ref {
            source: n.id.clone(),
            kind: EdgeKind::Extends,
            target_name: "Base".into(),
            context: Some("import p.Base;".into()),
        };
        st.replace_file("a.java", std::slice::from_ref(&n), std::slice::from_ref(&r))
            .unwrap();
        let files = st.files().unwrap();
        assert_eq!(files[0].state, FileState::Indexed);
        assert_eq!(files[1].state, FileState::Pending);
        assert_eq!(st.refs().unwrap(), vec![r]);
        // Remplacement : l'ancien contenu disparaît.
        let n2 = ty("p.A2", "a.java");
        st.replace_file("a.java", std::slice::from_ref(&n2), &[])
            .unwrap();
        assert_eq!(st.nodes().unwrap(), vec![n2]);
        assert!(st.refs().unwrap().is_empty());
    }

    #[test]
    fn replace_file_is_atomic_on_error() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.java")]).unwrap();
        let n = ty("p.A", "a.java");
        st.replace_file("a.java", std::slice::from_ref(&n), &[])
            .unwrap();
        let bad = Ref {
            source: "type:inconnu".into(),
            kind: EdgeKind::Extends,
            target_name: "X".into(),
            context: None,
        };
        assert!(st
            .replace_file("a.java", &[ty("p.B", "a.java")], &[bad])
            .is_err());
        assert_eq!(st.nodes().unwrap(), vec![n]);
        assert!(st.replace_file("zzz", &[], &[]).is_err());
        // Nœud rattaché à un autre fichier : rejeté.
        assert!(st
            .replace_file("a.java", &[ty("p.C", "autre.java")], &[])
            .is_err());
    }

    #[test]
    fn external_nodes_have_no_file_and_duplicates_are_merged() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("pom.xml")]).unwrap();
        let dep = Node::new(
            NodeKind::Dependency,
            "org.slf4j:slf4j-api",
            "slf4j-api",
            None,
            None,
            None,
        );
        let m = Node::new(
            NodeKind::Module,
            "core",
            "core",
            Some("pom.xml"),
            None,
            Some("résumé"),
        );
        st.replace_file("pom.xml", &[m.clone(), dep.clone(), m.clone()], &[])
            .unwrap();
        let nodes = st.nodes().unwrap();
        assert_eq!(nodes.len(), 2);
        assert!(nodes.contains(&dep) && nodes.contains(&m));
    }

    #[test]
    fn remove_file_deletes_nodes_refs_and_edges() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.java"), file("b.java")])
            .unwrap();
        let a = ty("p.A", "a.java");
        let b = ty("p.B", "b.java");
        st.replace_file(
            "a.java",
            std::slice::from_ref(&a),
            &[Ref {
                source: a.id.clone(),
                kind: EdgeKind::Imports,
                target_name: "B".into(),
                context: None,
            }],
        )
        .unwrap();
        st.replace_file("b.java", std::slice::from_ref(&b), &[])
            .unwrap();
        st.replace_edges(&[Edge {
            source: a.id.clone(),
            target: b.id.clone(),
            kind: EdgeKind::Imports,
        }])
        .unwrap();
        assert_eq!(st.edges().unwrap().len(), 1);
        assert!(st.remove_file("b.java").unwrap());
        assert!(!st.remove_file("b.java").unwrap());
        assert_eq!(st.nodes().unwrap(), vec![a]);
        assert!(st.edges().unwrap().is_empty());
        assert_eq!(st.refs().unwrap().len(), 1);
        assert!(st.remove_file("a.java").unwrap());
        assert!(st.refs().unwrap().is_empty());
    }

    #[test]
    fn reset_empties_graph_and_summary_roundtrip() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        st.set_summary("texte", 42).unwrap();
        assert_eq!(st.summary().unwrap(), Some(("texte".to_string(), 42)));
        st.set_summary("autre", 43).unwrap();
        assert_eq!(st.summary().unwrap(), Some(("autre".to_string(), 43)));
        st.reset().unwrap();
        assert!(st.files().unwrap().is_empty());
        assert!(st.nodes().unwrap().is_empty());
        assert_eq!(st.summary().unwrap(), None);
        assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn node_declared_by_two_files_keeps_refs_of_both() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.java"), file("b.java")])
            .unwrap();
        let mk = |f: &str, t: &str| {
            (
                ty("p.A", f),
                Ref {
                    source: "type:p.A".into(),
                    kind: EdgeKind::Imports,
                    target_name: t.into(),
                    context: None,
                },
            )
        };
        let (na, ra) = mk("a.java", "X");
        let (nb, rb) = mk("b.java", "Y");
        st.replace_file("a.java", &[na], &[ra]).unwrap();
        st.replace_file("b.java", &[nb], &[rb]).unwrap();
        assert_eq!(st.nodes().unwrap().len(), 1);
        assert_eq!(st.refs().unwrap().len(), 2);
        assert!(st
            .files()
            .unwrap()
            .iter()
            .all(|f| f.state == FileState::Indexed));
        // Le premier déclarant part : le nœud reste, rattaché au second.
        assert!(st.remove_file("a.java").unwrap());
        let nodes = st.nodes().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].file.as_deref(), Some("b.java"));
        assert_eq!(st.refs().unwrap().len(), 1);
        // Le dernier part : le nœud disparaît.
        assert!(st.remove_file("b.java").unwrap());
        assert!(st.nodes().unwrap().is_empty());
    }

    #[test]
    fn fileless_nodes_follow_their_declaring_files() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("pom.xml"), file("b/pom.xml")])
            .unwrap();
        let dep = Node::new(
            NodeKind::Dependency,
            "org.slf4j:slf4j-api",
            "slf4j-api",
            None,
            None,
            None,
        );
        st.replace_file("pom.xml", std::slice::from_ref(&dep), &[])
            .unwrap();
        st.replace_file("b/pom.xml", std::slice::from_ref(&dep), &[])
            .unwrap();
        assert!(st.remove_file("pom.xml").unwrap());
        assert_eq!(st.nodes().unwrap(), vec![dep.clone()]);
        // Mise à jour du fichier déclarant : la dépendance disparaît si elle n'est plus déclarée.
        st.replace_file("b/pom.xml", &[], &[]).unwrap();
        assert!(st.nodes().unwrap().is_empty());
        st.replace_file("b/pom.xml", std::slice::from_ref(&dep), &[])
            .unwrap();
        assert!(st.remove_file("b/pom.xml").unwrap());
        assert!(st.nodes().unwrap().is_empty());
    }

    fn concept(name: &str) -> Node {
        Node::new(NodeKind::Concept, name, name, None, None, None)
    }
    fn mention(src: &str, target: &str) -> Ref {
        Ref {
            source: src.into(),
            kind: EdgeKind::Mentions,
            target_name: target.into(),
            context: None,
        }
    }
    fn origins(st: &Store, table: &str) -> Vec<String> {
        let mut q = st
            .conn
            .prepare(&format!("SELECT origin FROM {table} ORDER BY origin"))
            .unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn req009_ac7_older_version_read_error_build_recreates() {
        let dir = tempdir().unwrap();
        drop(Store::open_or_create(dir.path()).unwrap());
        let c = Connection::open(db_path(dir.path())).unwrap();
        c.pragma_update(None, "user_version", 4).unwrap();
        drop(c);
        let e = Store::open_readonly(dir.path()).err().unwrap();
        assert!(e.to_string().contains("nephila build"), "{e}");
        let st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION);
        assert!(st.files_to_enrich().unwrap().is_empty());
    }

    // --- REQ-057 : colonne qualified_rev (schéma 6) ---

    fn rev_of(q: &str) -> String {
        q.chars().rev().collect()
    }

    /// Chaque nœud porte son nom qualifié inversé ; rend le nombre de nœuds vérifiés.
    fn assert_all_rev(st: &Store) -> usize {
        let mut q = st
            .conn
            .prepare("SELECT qualified, qualified_rev FROM nodes")
            .unwrap();
        let rows: Vec<(String, String)> = q
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        for (qualified, rev) in &rows {
            assert_eq!(rev, &rev_of(qualified), "{qualified}");
            assert!(!rev.is_empty());
        }
        rows.len()
    }

    #[test]
    fn req057_qualified_rev_is_written_by_every_node_write_path() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION);
        st.insert_pending_files(&[file("a.md"), file("b.md")])
            .unwrap();
        // Structure d'un fichier, noms non ASCII compris.
        st.replace_structure(
            "a.md",
            &[ty("p.Écran.Tâche", "a.md"), ty("p.A", "a.md")],
            &[],
        )
        .unwrap();
        // Nœud partagé déclaré par deux fichiers.
        let shared = Node::new(NodeKind::Package, "p.partagé", "partagé", None, None, None);
        st.replace_structure("b.md", std::slice::from_ref(&shared), &[])
            .unwrap();
        // Dépendances dérivées.
        let dep = Node::new(NodeKind::Dependency, "org.ünï:lib", "lib", None, None, None);
        st.replace_derived_dependencies(&[dep]).unwrap();
        assert!(assert_all_rev(&st) >= 4);
        // Mise à jour d'un nœud : la colonne reste juste.
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        assert!(assert_all_rev(&st) >= 3);
        let rev: String = st
            .conn
            .query_row(
                "SELECT qualified_rev FROM nodes WHERE id = 'dependency:org.ünï:lib'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(rev, "bil:ïnü.gro");
    }

    #[test]
    fn req057_ac1_resolution_queries_use_indexes() {
        let dir = tempdir().unwrap();
        let st = Store::open_or_create(dir.path()).unwrap();
        let plans = [
            (RESOLVE_ID, 1, None),
            (RESOLVE_QUALIFIED, 1, None),
            (RESOLVE_SHORT, 1, None),
            (RESOLVE_SUFFIX, 2, Some("idx_nodes_qualified_rev")),
        ];
        for (sql, n, index) in plans {
            let params: Vec<&str> = ["a", "b"][..n].to_vec();
            let mut stmt = st
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let details: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(params), |r| r.get(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(!details.is_empty());
            for d in &details {
                assert!(!d.contains("SCAN nodes"), "{sql} : {d}");
            }
            if let Some(i) = index {
                assert!(details.iter().any(|d| d.contains(i)), "{details:?}");
            }
        }
    }

    /// Assistant « schéma 6 de la 0.20.0 » (DEC-073 point 6), en SQL écrit en dur : `refs`
    /// recréée avec `AUTOINCREMENT` et `context` rempli depuis `file_contexts`, index de la
    /// 0.20.0, `file_contexts` et `idx_declarations_node_file` supprimés, versions 6.
    const SCHEMA6_DOWNGRADE: &str = "BEGIN;
        CREATE TABLE refs_old (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            source TEXT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
            file TEXT NOT NULL REFERENCES files(path) ON DELETE CASCADE,
            kind TEXT NOT NULL,
            target_name TEXT NOT NULL,
            context TEXT,
            origin TEXT NOT NULL DEFAULT 'parse' CHECK (origin IN ('parse', 'llm'))
        );
        INSERT INTO refs_old(id, source, file, kind, target_name, context, origin)
            SELECT r.id, r.source, r.file, r.kind, r.target_name,
                   (SELECT c.context FROM file_contexts c WHERE c.file = r.file AND r.origin = 'parse'),
                   r.origin
            FROM refs r ORDER BY r.id;
        DROP TABLE refs;
        ALTER TABLE refs_old RENAME TO refs;
        CREATE INDEX idx_refs_source ON refs(source);
        CREATE INDEX idx_refs_file ON refs(file);
        CREATE INDEX idx_refs_target ON refs(target_name);
        CREATE INDEX idx_edges_source ON edges(source);
        CREATE INDEX idx_declarations_node ON declarations(node);
        DROP INDEX idx_declarations_node_file;
        DROP TABLE file_contexts;
        UPDATE meta SET value = '6' WHERE key = 'schema_version';
        PRAGMA user_version = 6;
        COMMIT;";

    /// Assistant « schéma 9 » (DEC-138), en SQL écrit en dur : colonne `enrichments.language` et
    /// clé `meta.enrich_language` supprimées, versions 9.
    const SCHEMA9_DOWNGRADE: &str = "BEGIN;
        ALTER TABLE enrichments DROP COLUMN language;
        DELETE FROM meta WHERE key = 'enrich_language';
        UPDATE meta SET value = '9' WHERE key = 'schema_version';
        PRAGMA user_version = 9;
        COMMIT;";

    const SCHEMA8_DOWNGRADE: &str = "BEGIN;
        DROP TABLE node_communities;
        DROP TABLE communities;
        UPDATE meta SET value = '8' WHERE key = 'schema_version';
        PRAGMA user_version = 8;
        COMMIT;";

    /// Assistant « schéma 7 de la 0.21.0 » (DEC-076 point 6), en SQL écrit en dur : index
    /// nouveaux supprimés, trois colonnes de `refs` retirées, clé `meta.resolution` supprimée,
    /// versions 7.
    const SCHEMA7_DOWNGRADE: &str = "BEGIN;
        DROP INDEX idx_refs_key;
        DROP INDEX idx_refs_head;
        DROP INDEX idx_refs_unresolved;
        ALTER TABLE refs DROP COLUMN target_key;
        ALTER TABLE refs DROP COLUMN target_head;
        ALTER TABLE refs DROP COLUMN unresolved;
        DELETE FROM meta WHERE key = 'resolution';
        UPDATE meta SET value = '7' WHERE key = 'schema_version';
        PRAGMA user_version = 7;
        COMMIT;";

    /// Assistant « schéma 12 » (DEC-190), en SQL écrit en dur : une entrée par chemin (celle de plus
    /// grand `used_at`), sans `used_at`, versions 12.
    const SCHEMA12_DOWNGRADE: &str = "BEGIN;
        CREATE TABLE enrichments_12 (
            path           TEXT PRIMARY KEY,
            content_hash   TEXT NOT NULL,
            model          TEXT NOT NULL,
            prompt_version INTEGER NOT NULL,
            payload        TEXT NOT NULL,
            language       TEXT NOT NULL
        );
        INSERT INTO enrichments_12(path, content_hash, model, prompt_version, payload, language)
            SELECT e.path, e.content_hash, e.model, e.prompt_version, e.payload, e.language
            FROM enrichments e
            WHERE e.rowid = (SELECT x.rowid FROM enrichments x WHERE x.path = e.path
                             ORDER BY x.used_at DESC, x.rowid DESC LIMIT 1);
        DROP TABLE enrichments;
        ALTER TABLE enrichments_12 RENAME TO enrichments;
        UPDATE meta SET value = '12' WHERE key = 'schema_version';
        PRAGMA user_version = 12;
        COMMIT;";

    /// Assistant « schéma 13 » (DEC-196), en SQL écrit en dur : table `subsystem_names` et colonne
    /// `communities.description` supprimées, versions 13.
    const SCHEMA13_DOWNGRADE: &str = "BEGIN;
        DROP TABLE subsystem_names;
        ALTER TABLE communities DROP COLUMN description;
        UPDATE meta SET value = '13' WHERE key = 'schema_version';
        PRAGMA user_version = 13;
        COMMIT;";

    /// Assistant « schéma 14 » (DEC-208), en SQL écrit en dur : colonne `enrichments.served_model`
    /// supprimée, versions 14.
    const SCHEMA14_DOWNGRADE: &str = "BEGIN;
        ALTER TABLE enrichments DROP COLUMN served_model;
        UPDATE meta SET value = '14' WHERE key = 'schema_version';
        PRAGMA user_version = 14;
        COMMIT;";

    /// Assistant « schéma 15 » (DEC-217), en SQL écrit en dur : index plein texte supprimé.
    const SCHEMA15_DOWNGRADE: &str = "BEGIN;
        ALTER TABLE enrichments DROP COLUMN nodes_hash;
        DROP TRIGGER nodes_fts_ai;
        DROP TRIGGER nodes_fts_ad;
        DROP TRIGGER nodes_fts_au;
        DROP TABLE nodes_fts;
        UPDATE meta SET value = '15' WHERE key = 'schema_version';
        PRAGMA user_version = 15;
        COMMIT;";

    /// Ramène un graphe de schéma 17 au schéma 16 (DEC-222) : colonne `nodes_hash` supprimée.
    fn downgrade_to_16(repo: &Path) {
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(
                "BEGIN;
                 ALTER TABLE enrichments DROP COLUMN nodes_hash;
                 UPDATE meta SET value = '16' WHERE key = 'schema_version';
                 PRAGMA user_version = 16;
                 COMMIT;",
            )
            .unwrap();
    }

    /// Ramène un graphe de schéma 17 au schéma 15 (DEC-217).
    fn downgrade_to_15(repo: &Path) {
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA15_DOWNGRADE)
            .unwrap();
    }

    /// Ramène un graphe de schéma 16 au schéma 14 (le 15 d'abord, DEC-208).
    fn downgrade_to_14(repo: &Path) {
        downgrade_to_15(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA14_DOWNGRADE)
            .unwrap();
    }

    /// Ramène un graphe de schéma 16 au schéma 13 (le 14 d'abord, DEC-196).
    fn downgrade_to_13(repo: &Path) {
        downgrade_to_14(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA13_DOWNGRADE)
            .unwrap();
    }

    /// Ramène un graphe de schéma 15 au schéma 12 (le 13 d'abord, DEC-196, puis DEC-190).
    fn downgrade_to_12(repo: &Path) {
        downgrade_to_13(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA12_DOWNGRADE)
            .unwrap();
    }

    const SCHEMA11_DOWNGRADE: &str = "BEGIN;
        ALTER TABLE declarations DROP COLUMN doc;
        UPDATE meta SET value = '11' WHERE key = 'schema_version';
        PRAGMA user_version = 11;
        COMMIT;";

    /// Ramène un graphe de schéma 12 au schéma 11 (DEC-180).
    fn downgrade_to_11(repo: &Path) {
        downgrade_to_12(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA11_DOWNGRADE)
            .unwrap();
    }

    const SCHEMA10_DOWNGRADE: &str = "BEGIN;
        DROP TABLE enrich_calls;
        UPDATE meta SET value = '10' WHERE key = 'schema_version';
        PRAGMA user_version = 10;
        COMMIT;";

    /// Ramène un graphe de schéma 12 au schéma 10 (le schéma 11 d'abord, DEC-173).
    fn downgrade_to_10(repo: &Path) {
        downgrade_to_11(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA10_DOWNGRADE)
            .unwrap();
    }

    /// Ramène un graphe de schéma 11 au schéma 9 (le schéma 10 d'abord, DEC-138).
    fn downgrade_to_9(repo: &Path) {
        downgrade_to_10(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA9_DOWNGRADE)
            .unwrap();
    }

    /// Ramène un graphe de schéma 11 au schéma 8 de la 0.24.4 (le schéma 9 d'abord, DEC-120).
    fn downgrade_to_8(repo: &Path) {
        downgrade_to_9(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA8_DOWNGRADE)
            .unwrap();
    }

    /// Ramène un graphe de schéma 9 au schéma 7 de la 0.21.0 (le schéma 8 d'abord).
    fn downgrade_to_7(repo: &Path) {
        downgrade_to_8(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA7_DOWNGRADE)
            .unwrap();
    }

    /// Ramène un graphe de schéma 8 au schéma 6 de la 0.20.0 (le schéma 7 d'abord).
    fn downgrade_to_6(repo: &Path) {
        downgrade_to_7(repo);
        Connection::open(db_path(repo))
            .unwrap()
            .execute_batch(SCHEMA6_DOWNGRADE)
            .unwrap();
    }

    /// Ramène un graphe de schéma 8 au schéma 5 (6, puis 6 -> 5).
    fn downgrade_to_5(repo: &Path) {
        downgrade_to_6(repo);
        let c = Connection::open(db_path(repo)).unwrap();
        c.execute_batch(
            "DROP INDEX idx_nodes_qualified_rev; ALTER TABLE nodes DROP COLUMN qualified_rev;
             UPDATE meta SET value = '5' WHERE key = 'schema_version'; PRAGMA user_version = 5;",
        )
        .unwrap();
    }

    fn dump(st: &Store, table: &str, cols: &str) -> Vec<Vec<Option<String>>> {
        let n = cols.split(',').count();
        let mut q = st
            .conn
            .prepare(&format!("SELECT {cols} FROM {table} ORDER BY 1, 2"))
            .unwrap();
        q.query_map([], |r| {
            (0..n)
                .map(|i| {
                    Ok(match r.get_ref(i)? {
                        rusqlite::types::ValueRef::Null => None,
                        v => Some(format!("{v:?}")),
                    })
                })
                .collect()
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
    }

    fn populated(repo: &Path) -> Store {
        let mut st = Store::open_or_create(repo).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        st.replace_structure("a.md", &[ty("p.Écran", "a.md"), ty("p.B", "a.md")], &[])
            .unwrap();
        st.replace_derived_dependencies(&[Node::new(
            NodeKind::Dependency,
            "g:lib",
            "lib",
            None,
            None,
            None,
        )])
        .unwrap();
        st
    }

    const SNAP: [(&str, &str); 4] = [
        ("files", "path,hash,size,mtime,recorded_at,state"),
        (
            "nodes",
            "id,kind,qualified,short,file,subkind,summary,summary_file",
        ),
        ("edges", "source,target,kind"),
        (
            "enrichments",
            "path,content_hash,model,prompt_version,payload",
        ),
    ];

    fn snapshot5(st: &Store) -> Vec<Vec<Vec<Option<String>>>> {
        let mut out: Vec<Vec<Vec<Option<String>>>> =
            SNAP.iter().map(|(t, c)| dump(st, t, c)).collect();
        // Les références (contexte compris) se lisent par l'API, quel que soit le schéma.
        out.push(
            st.refs_with_origin()
                .unwrap()
                .into_iter()
                .map(|(r, o)| {
                    vec![
                        Some(r.source),
                        Some(r.kind.as_str().to_string()),
                        Some(r.target_name),
                        r.context,
                        Some(format!("{o:?}")),
                    ]
                })
                .collect(),
        );
        out
    }

    #[test]
    fn req057_schema5_is_migrated_in_place_by_open_or_create_and_open_existing() {
        for existing in [false, true] {
            let dir = tempdir().unwrap();
            drop(populated(dir.path()));
            downgrade_to_5(dir.path());
            let before = {
                let st = Store::open_readonly(dir.path()).unwrap();
                snapshot5(&st)
            };
            let st = if existing {
                Store::open_existing(dir.path()).unwrap()
            } else {
                Store::open_or_create(dir.path()).unwrap()
            };
            assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION);
            assert_eq!(assert_all_rev(&st), 3);
            let idx: i64 = st
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND name = 'idx_nodes_qualified_rev'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(idx, 1);
            let v: String = st
                .conn
                .query_row(
                    "SELECT value FROM meta WHERE key = 'schema_version'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(v, SCHEMA_VERSION.to_string());
            assert_eq!(snapshot5(&st), before);
        }
    }

    #[test]
    fn req057_open_readonly_accepts_schema5_without_touching_the_file() {
        let dir = tempdir().unwrap();
        drop(populated(dir.path()));
        downgrade_to_5(dir.path());
        let bytes = std::fs::read(db_path(dir.path())).unwrap();
        let st = Store::open_readonly(dir.path()).unwrap();
        assert_eq!(st.schema_version().unwrap(), 5);
        assert_eq!(st.count_nodes().unwrap(), 3);
        drop(st);
        assert_eq!(st_user_version(dir.path()), 5);
        assert_eq!(std::fs::read(db_path(dir.path())).unwrap(), bytes);
    }

    fn st_user_version(repo: &Path) -> i32 {
        Connection::open(db_path(repo))
            .unwrap()
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    }

    #[test]
    fn req057_schema4_still_recreated_by_build_and_refused_by_open_existing() {
        let dir = tempdir().unwrap();
        drop(populated(dir.path()));
        Connection::open(db_path(dir.path()))
            .unwrap()
            .pragma_update(None, "user_version", 4)
            .unwrap();
        assert!(Store::open_existing(dir.path()).is_err());
        let st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(st.count_nodes().unwrap(), 0);
    }

    #[test]
    fn req024_ac7_replace_structure_erases_summaries_and_concepts() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        let a = ty("p.A", "a.md");
        st.replace_structure("a.md", std::slice::from_ref(&a), &[])
            .unwrap();
        assert_eq!(st.files_to_enrich().unwrap().len(), 1);
        st.apply_enrichment(
            "a.md",
            "h",
            "m",
            "français",
            &[("type:p.A".into(), "résumé".into())],
            &[concept("idée")],
            &[mention("type:p.A", "idée")],
        )
        .unwrap();
        assert!(st.files_to_enrich().unwrap().is_empty());
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        assert_eq!(origins(&st, "refs"), vec!["llm"]);
        assert_eq!(origins(&st, "declarations"), vec!["llm", "parse"]);
        let n = st.nodes().unwrap();
        assert_eq!(n.len(), 2);
        assert_eq!(
            n.iter()
                .find(|n| n.id == "type:p.A")
                .unwrap()
                .summary
                .as_deref(),
            Some("résumé")
        );
        // Le fichier est modifié puis réanalysé : résumés, concepts, références llm et marque
        // disparaissent (un contenu inchangé réappliquerait l'enrichissement conservé).
        let mut modified = file("a.md");
        modified.hash = "h2".into();
        st.insert_files(&[modified]).unwrap();
        st.replace_structure("a.md", &[a], &[]).unwrap();
        let n = st.nodes().unwrap();
        assert_eq!(n.len(), 1);
        assert!(n[0].summary.is_none());
        assert!(st.refs().unwrap().is_empty());
        assert_eq!(st.enriched_hash("a.md").unwrap(), None);
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
    }

    #[test]
    fn req024_ac7_shared_node_summary_from_other_file_is_kept() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md"), file("b.md")])
            .unwrap();
        let shared = concept("pkg");
        st.replace_structure("a.md", &[shared.clone(), ty("p.A", "a.md")], &[])
            .unwrap();
        st.replace_structure("b.md", &[shared, ty("p.B", "b.md")], &[])
            .unwrap();
        st.apply_enrichment(
            "b.md",
            "h",
            "m",
            "français",
            &[
                ("concept:pkg".into(), "partagé".into()),
                ("type:p.B".into(), "propre à b".into()),
            ],
            &[],
            &[],
        )
        .unwrap();
        st.replace_structure("a.md", &[concept("pkg"), ty("p.A", "a.md")], &[])
            .unwrap();
        let summary = |id: &str| {
            st.nodes()
                .unwrap()
                .into_iter()
                .find(|n| n.id == id)
                .unwrap()
                .summary
        };
        assert_eq!(summary("concept:pkg").as_deref(), Some("partagé"));
        assert_eq!(summary("type:p.B").as_deref(), Some("propre à b"));
    }

    #[test]
    fn req024_ac7_remove_file_clears_summary_of_shared_node() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md"), file("b.md")])
            .unwrap();
        let shared = concept("pkg");
        st.replace_structure("a.md", std::slice::from_ref(&shared), &[])
            .unwrap();
        st.replace_structure("b.md", std::slice::from_ref(&shared), &[])
            .unwrap();
        st.apply_enrichment(
            "a.md",
            "h",
            "m",
            "français",
            &[("concept:pkg".into(), "résumé".into())],
            &[],
            &[],
        )
        .unwrap();
        assert!(st.remove_file("a.md").unwrap());
        let n = st.nodes().unwrap();
        assert_eq!(n.len(), 1);
        assert!(n[0].summary.is_none());
    }

    #[test]
    fn dec014_shared_concept_removed_with_last_llm_declarer() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md"), file("b.md")])
            .unwrap();
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        st.replace_structure("b.md", &[ty("p.B", "b.md")], &[])
            .unwrap();
        for (f, s) in [("a.md", "type:p.A"), ("b.md", "type:p.B")] {
            st.apply_enrichment(
                f,
                "h",
                "m",
                "français",
                &[],
                &[concept("c")],
                &[mention(s, "c")],
            )
            .unwrap();
        }
        assert_eq!(st.nodes().unwrap().len(), 3);
        // a.md est ré-enrichi sans le concept : b.md le déclare encore.
        st.apply_enrichment("a.md", "h", "m", "français", &[], &[], &[])
            .unwrap();
        assert!(st.nodes().unwrap().iter().any(|n| n.id == "concept:c"));
        assert_eq!(st.refs().unwrap().len(), 1);
        st.apply_enrichment("b.md", "h", "m", "français", &[], &[], &[])
            .unwrap();
        assert!(!st.nodes().unwrap().iter().any(|n| n.id == "concept:c"));
        assert_eq!(st.nodes().unwrap().len(), 2);
    }

    #[test]
    fn files_to_enrich_for_given_settings() {
        let (_d, mut st) = enriched_store();
        let paths = |v: Vec<FileRecord>| -> Vec<String> { v.into_iter().map(|f| f.path).collect() };
        assert!(st
            .files_to_enrich_for(
                Some(&["m".into()]),
                Some("français"),
                false,
                &EnrichScope::default()
            )
            .unwrap()
            .is_empty());
        assert_eq!(
            paths(
                st.files_to_enrich_for(
                    Some(&["autre".into()]),
                    Some("français"),
                    false,
                    &EnrichScope::default()
                )
                .unwrap()
            ),
            vec!["a.md"]
        );
        assert_eq!(
            paths(
                st.files_to_enrich_for(
                    Some(&["m".into()]),
                    Some("english"),
                    false,
                    &EnrichScope::default()
                )
                .unwrap()
            ),
            vec!["a.md"]
        );
        // Sans modèle, aucune entrée ne vaut : tous les fichiers de la portée.
        st.insert_pending_files(&[file("b.md"), file("C.java")])
            .unwrap();
        st.replace_structure("b.md", &[ty("p.B", "b.md")], &[])
            .unwrap();
        st.replace_structure("C.java", &[ty("p.C", "C.java")], &[])
            .unwrap();
        assert_eq!(
            paths(
                st.files_to_enrich_for(None, Some("français"), false, &EnrichScope::default())
                    .unwrap()
            ),
            vec!["a.md", "b.md"]
        );
        assert_eq!(
            paths(
                st.files_to_enrich_for(None, Some("français"), true, &EnrichScope::default())
                    .unwrap()
            ),
            vec!["C.java", "a.md", "b.md"]
        );
        // Réglages de `meta` absents : le modèle n'est pas comparé (AC-184-10).
        assert_eq!(paths(st.files_to_enrich().unwrap()), vec!["b.md"]);
        // Les réglages de `meta` ne changent pas le résultat des réglages donnés.
        st.set_enrich_model("autre").unwrap();
        assert!(st
            .files_to_enrich_for(
                Some(&["m".into()]),
                Some("français"),
                false,
                &EnrichScope::default()
            )
            .unwrap()
            .iter()
            .all(|f| f.path != "a.md"));
    }

    #[test]
    fn files_to_enrich_iff_enriched_hash_differs() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md"), file("b.md")])
            .unwrap();
        // En attente (illisible) : pas à enrichir.
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        let paths = |st: &Store| -> Vec<String> {
            st.files_to_enrich()
                .unwrap()
                .into_iter()
                .map(|f| f.path)
                .collect()
        };
        assert_eq!(paths(&st), vec!["a.md"]);
        st.apply_enrichment("a.md", "autre", "m", "français", &[], &[], &[])
            .unwrap();
        assert_eq!(paths(&st), vec!["a.md"]);
        st.apply_enrichment("a.md", "h", "m", "français", &[], &[], &[])
            .unwrap();
        assert!(paths(&st).is_empty());
        // Contenu modifié : l'empreinte diffère à nouveau.
        let mut f = file("a.md");
        f.hash = "h2".into();
        st.insert_files(&[f]).unwrap();
        assert_eq!(paths(&st), vec!["a.md"]);
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
    }

    fn enriched_store() -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        st.apply_enrichment(
            "a.md",
            "h",
            "m",
            "français",
            &[("type:p.A".into(), "résumé".into())],
            &[concept("idée")],
            &[mention("type:p.A", "idée")],
        )
        .unwrap();
        (dir, st)
    }

    fn req196_ac1_store(paths: &[&str]) -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let files: Vec<_> = paths.iter().map(|p| file(p)).collect();
        st.insert_pending_files(&files).unwrap();
        for p in paths {
            st.replace_structure(p, &[ty(&format!("p.{p}"), p)], &[])
                .unwrap();
            st.apply_enrichment(p, "h", "m-old", "français", &[], &[], &[])
                .unwrap();
        }
        (dir, st)
    }

    #[test]
    fn req196_ac1_count_enriched_with_other_model() {
        let (_d, st) = req196_ac1_store(&["a.md", "b.md", "A.java", "pom.xml"]);
        // Portée : documents seuls, ou avec le code.
        assert_eq!(
            st.count_enriched_with_other_model(&["m-new".into()], false, &EnrichScope::default())
                .unwrap(),
            2
        );
        assert_eq!(
            st.count_enriched_with_other_model(&["m-new".into()], true, &EnrichScope::default())
                .unwrap(),
            4
        );
        // Le modèle déjà utilisé n'est pas compté.
        assert_eq!(
            st.count_enriched_with_other_model(&["m-old".into()], true, &EnrichScope::default())
                .unwrap(),
            0
        );
        // Langue ou version de prompt différentes : la ligne est comptée comme les autres.
        st.conn
            .execute(
                "UPDATE enrichments SET language = 'English', prompt_version = 99 WHERE path = 'a.md'",
                [],
            )
            .unwrap();
        assert_eq!(
            st.count_enriched_with_other_model(&["m-new".into()], false, &EnrichScope::default())
                .unwrap(),
            2
        );
        assert_eq!(
            st.count_enriched_with_other_model(&["m-old".into()], false, &EnrichScope::default())
                .unwrap(),
            0
        );
        // Contenu modifié : l'entrée ne vaut plus.
        st.conn
            .execute("UPDATE files SET hash = 'h2' WHERE path = 'b.md'", [])
            .unwrap();
        assert_eq!(
            st.count_enriched_with_other_model(&["m-new".into()], false, &EnrichScope::default())
                .unwrap(),
            1
        );
    }

    fn scope_exclude(pattern: &str) -> EnrichScope {
        EnrichScope {
            personal_exclude: vec![pattern.to_string()],
            ..EnrichScope::default()
        }
    }

    #[test]
    fn req207_ac7_enrich_scope_absent_is_default_and_roundtrips() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(st.enrich_scope().unwrap(), EnrichScope::default());
        let scope = EnrichScope {
            personal_include: vec!["src/**".into()],
            personal_exclude: vec!["a/".into()],
            project_include: vec!["b/".into()],
            project_exclude: vec!["c/".into()],
        };
        st.set_enrich_scope(&scope).unwrap();
        assert_eq!(st.enrich_scope().unwrap(), scope);
        // Valeur illisible : liste par défaut.
        st.conn
            .execute("UPDATE meta SET value = 'x' WHERE key = 'enrich_scope'", [])
            .unwrap();
        assert_eq!(st.enrich_scope().unwrap(), EnrichScope::default());
    }

    fn lot(id: &str) -> EnrichBatch {
        EnrichBatch {
            id: id.into(),
            provider: "anthropic".into(),
            address: crate::store::address_fingerprint("http://127.0.0.1:1"),
        }
    }

    #[test]
    fn req215_enrich_batches_absent_is_empty_and_roundtrips() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        assert!(st.enrich_batches().unwrap().is_empty());
        let version: i64 = st
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        let lots = vec![lot("msgbatch_1"), lot("msgbatch_2")];
        st.set_enrich_batches(&lots).unwrap();
        assert_eq!(st.enrich_batches().unwrap(), lots);
        let raw: String = st
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'enrich_batches'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            raw.contains("msgbatch_1") && raw.contains("\"address\""),
            "{raw}"
        );
        assert!(!raw.contains("127.0.0.1"), "{raw}");
        // Oubli : liste vide.
        st.set_enrich_batches(&[]).unwrap();
        assert!(st.enrich_batches().unwrap().is_empty());
        let after: i64 = st
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, after);
        // Valeur illisible : vide.
        st.set_enrich_batches(&lots).unwrap();
        st.conn
            .execute(
                "UPDATE meta SET value = 'x' WHERE key = 'enrich_batches'",
                [],
            )
            .unwrap();
        assert!(st.enrich_batches().unwrap().is_empty());
    }

    #[test]
    fn req215_enrich_batches_survive_reset_and_reset_with_pending_files() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let lots = vec![lot("msgbatch_1")];
        st.set_enrich_batches(&lots).unwrap();
        st.reset().unwrap();
        assert_eq!(st.enrich_batches().unwrap(), lots);
        st.reset_with_pending_files(&[file("a.md")]).unwrap();
        assert_eq!(st.enrich_batches().unwrap(), lots);
    }

    #[test]
    fn req215_address_fingerprint_is_blake3_and_hides_the_address() {
        let f = crate::store::address_fingerprint("https://h/?token=secret");
        assert_eq!(
            f,
            blake3::hash(b"https://h/?token=secret")
                .to_hex()
                .to_string()
        );
        assert!(!f.contains("secret"));
    }

    #[test]
    fn req207_ac7_enrich_scope_survives_reset_and_reset_with_pending_files() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let scope = scope_exclude("docs/");
        st.set_enrich_scope(&scope).unwrap();
        st.reset().unwrap();
        assert_eq!(st.enrich_scope().unwrap(), scope);
        st.reset_with_pending_files(&[file("a.md")]).unwrap();
        assert_eq!(st.enrich_scope().unwrap(), scope);
    }

    #[test]
    fn req207_ac4_files_to_enrich_follow_the_registered_scope() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let names = ["docs/a.md", "docs/migrations/b.md", "c.md"];
        st.insert_pending_files(&names.map(file)).unwrap();
        for p in names {
            st.replace_structure(p, &[ty(&format!("p.{p}"), p)], &[])
                .unwrap();
        }
        let paths = |st: &Store| -> Vec<String> {
            st.files_to_enrich()
                .unwrap()
                .into_iter()
                .map(|f| f.path)
                .collect()
        };
        // Sans valeur enregistrée : liste par défaut.
        assert_eq!(paths(&st), vec!["c.md", "docs/a.md"]);
        st.set_enrich_scope(&scope_exclude("docs/")).unwrap();
        assert_eq!(paths(&st), vec!["c.md"]);
        st.set_enrich_scope(&scope_exclude("nothing/")).unwrap();
        assert_eq!(paths(&st).len(), 3);
    }

    #[test]
    fn req207_ac8_count_enriched_with_other_model_ignores_out_of_scope_files() {
        let (_d, st) = req196_ac1_store(&["a.md", "docs/migrations/b.md"]);
        assert_eq!(
            st.count_enriched_with_other_model(&["m-new".into()], false, &EnrichScope::default())
                .unwrap(),
            1
        );
        assert_eq!(
            st.count_enriched_with_other_model(
                &["m-new".into()],
                false,
                &scope_exclude("nothing/")
            )
            .unwrap(),
            2
        );
    }

    #[test]
    fn req207_ac4_count_out_of_scope_counts_only_indexed_files_of_the_kind() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let names = [
            "a.md",
            "docs/migrations/b.md",
            "src/test/MainTest.java",
            "src/Main.java",
            "docs/migrations/pending.md",
        ];
        st.insert_pending_files(&names.map(file)).unwrap();
        for p in &names[..4] {
            st.replace_structure(p, &[ty(&format!("p.{p}"), p)], &[])
                .unwrap();
        }
        let scope = EnrichScope::default();
        // Documents seuls : le fichier de code écarté n'est pas compté.
        assert_eq!(st.count_out_of_scope(false, &scope).unwrap(), 1);
        assert_eq!(st.count_out_of_scope(true, &scope).unwrap(), 2);
        assert_eq!(
            st.count_out_of_scope(true, &scope_exclude("nothing/"))
                .unwrap(),
            0
        );
    }

    #[test]
    fn req196_ac1_count_enriched_with_other_model_empty_graph() {
        let dir = tempdir().unwrap();
        let st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(
            st.count_enriched_with_other_model(&["m".into()], true, &EnrichScope::default())
                .unwrap(),
            0
        );
    }

    #[test]
    fn req049_entry_is_written_by_apply_enrichment_and_survives_reset() {
        let (_d, mut st) = enriched_store();
        let e = st.enrichment_entry("a.md").unwrap().unwrap();
        assert_eq!(
            (e.content_hash.as_str(), e.model.as_str(), e.prompt_version),
            ("h", "m", PromptVersions::CURRENT.of_path("a.md"))
        );
        st.reset().unwrap();
        assert!(st.enrichment_entry("a.md").unwrap().is_some());
        st.reset_with_pending_files(&[file("a.md")]).unwrap();
        assert!(st.enrichment_entry("a.md").unwrap().is_some());
        assert!(st.nodes().unwrap().is_empty());
    }

    #[test]
    fn req049_entry_is_reapplied_when_the_content_is_unchanged() {
        let (_d, mut st) = enriched_store();
        let before = (st.nodes().unwrap(), st.refs_with_origin().unwrap().len());
        st.reset_with_pending_files(&[file("a.md")]).unwrap();
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        let mut after = st.nodes().unwrap();
        let mut b = before.0;
        after.sort_by(|x, y| x.id.cmp(&y.id));
        b.sort_by(|x, y| x.id.cmp(&y.id));
        assert_eq!(after, b);
        assert_eq!(st.refs_with_origin().unwrap().len(), before.1);
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
    }

    #[test]
    fn req049_reapplication_drops_elements_without_a_node_silently() {
        let (_d, mut st) = enriched_store();
        st.reset_with_pending_files(&[file("a.md")]).unwrap();
        // L'analyseur ne déclare plus `p.A` : résumé, mention et concept sont écartés.
        st.replace_structure("a.md", &[ty("p.Autre", "a.md")], &[])
            .unwrap();
        let nodes = st.nodes().unwrap();
        assert!(nodes.iter().all(|n| n.summary.is_none()));
        assert!(!nodes.iter().any(|n| n.kind == NodeKind::Concept));
        assert!(st.refs().unwrap().is_empty());
    }

    #[test]
    fn req049_entry_of_changed_content_is_kept_and_not_reapplied() {
        let (_d, mut st) = enriched_store();
        let mut modified = file("a.md");
        modified.hash = "h2".into();
        st.reset_with_pending_files(&[modified]).unwrap();
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        assert_eq!(st.enrichment_entry("a.md").unwrap(), None);
        let kept: i64 = st
            .conn
            .query_row("SELECT COUNT(*) FROM enrichments", [], |r| r.get(0))
            .unwrap();
        assert_eq!(kept, 1);
        assert!(st.nodes().unwrap().iter().all(|n| n.summary.is_none()));
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
    }

    #[test]
    fn req049_entry_of_an_unindexed_path_is_pruned() {
        let (_d, mut st) = enriched_store();
        st.reset_with_pending_files(&[]).unwrap();
        assert!(st.enrichment_entry("a.md").unwrap().is_some());
        assert_eq!(st.prune_enrichments().unwrap(), 1);
        assert_eq!(st.enrichment_entry("a.md").unwrap(), None);
    }

    #[test]
    fn req257_ac5_remove_file_keeps_the_entry_until_pruned() {
        let (_d, mut st) = enriched_store();
        st.remove_file("a.md").unwrap();
        assert!(st.enrichment_entry("a.md").unwrap().is_some());
        assert_eq!(st.prune_enrichments().unwrap(), 1);
        assert_eq!(st.enrichment_entry("a.md").unwrap(), None);
    }

    /// Orpheline `a.md` (résumé sur `type:p.A`) ; nouveaux fichiers `news` de même empreinte,
    /// chacun déclarant `declared`. Renvoie le magasin et le nombre de reprises.
    fn adoption(news: &[&str], declared: &str) -> (tempfile::TempDir, Store, usize) {
        let (d, mut st) = enriched_store();
        st.remove_file("a.md").unwrap();
        let files: Vec<_> = news.iter().map(|p| file(p)).collect();
        st.insert_pending_files(&files).unwrap();
        st.load_orphan_enrichments().unwrap();
        let items: Vec<_> = news
            .iter()
            .map(|p| (p.to_string(), vec![ty(declared, p)], vec![]))
            .collect();
        let n = st.replace_structures_counted(&items).unwrap();
        (d, st, n)
    }

    #[test]
    fn req257_ac5_orphan_entry_is_adopted_by_a_new_path() {
        let (_d, mut st, n) = adoption(&["b.md"], "p.A");
        assert_eq!(n, 1);
        let e = st.enrichment_entry("b.md").unwrap().unwrap();
        assert_eq!((e.content_hash.as_str(), e.model.as_str()), ("h", "m"));
        assert_eq!(e.language, "français");
        let summary = st
            .nodes()
            .unwrap()
            .into_iter()
            .find(|n| n.id == "type:p.A")
            .and_then(|n| n.summary);
        assert_eq!(summary.as_deref(), Some("résumé"));
        st.set_enrich_model("m").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        assert_eq!(st.prune_enrichments().unwrap(), 1);
        assert!(st.enrichment_entry("b.md").unwrap().is_some());
    }

    /// Source indexée `a.md` (résumé sur `type:p.A`, clé `m` / `français`), nouveau fichier `b.md`
    /// de même empreinte déclarant `declared`. `tweak` agit sur le magasin avant l'analyse.
    fn copy_from_indexed(
        b: &str,
        declared: &str,
        tweak: impl FnOnce(&mut Store),
    ) -> (tempfile::TempDir, Store, usize) {
        let (d, mut st) = enriched_store();
        st.set_enrich_model("m").unwrap();
        st.set_enrich_language("français").unwrap();
        tweak(&mut st);
        st.insert_pending_files(&[file(b)]).unwrap();
        st.load_orphan_enrichments().unwrap();
        let n = st
            .replace_structures_counted(&[(b.to_string(), vec![ty(declared, b)], vec![])])
            .unwrap();
        (d, st, n)
    }

    #[test]
    fn req292_ac2_a_indexed_source_is_copied() {
        let row = |st: &Store, path: &str| -> (String, Option<String>, i64) {
            st.conn
                .query_row(
                    "SELECT payload, nodes_hash, prompt_version FROM enrichments WHERE path = ?1",
                    [path],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .unwrap()
        };
        let (_d0, st0) = enriched_store();
        let a_before = row(&st0, "a.md");
        let (_d, st, n) = copy_from_indexed("b.md", "p.A", |_| {});
        assert_eq!(n, 1);
        assert_eq!(row(&st, "a.md"), a_before);
        let b = row(&st, "b.md");
        assert_eq!(b.2, a_before.2);
        assert_eq!(b.1, Some(nodes_hash_of(&["type:p.A".to_string()])));
        let e = st.enrichment_entry("b.md").unwrap().unwrap();
        assert_eq!((e.content_hash.as_str(), e.model.as_str()), ("h", "m"));
        assert_eq!(e.language, "français");
        let marked: i64 = st
            .conn
            .query_row(
                "SELECT COUNT(*) FROM enrichments WHERE path = 'b.md' AND nodes_hash IS NULL",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(marked, 0);
        let nodes = st.nodes().unwrap();
        let summary = nodes
            .iter()
            .find(|n| n.id == "type:p.A")
            .and_then(|n| n.summary.clone());
        assert_eq!(summary.as_deref(), Some("résumé"));
        assert!(st.enrichment_entry("a.md").unwrap().is_some());
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
    }

    #[test]
    fn req292_ac2_b_source_of_another_model_is_not_copied() {
        let (_d, st, n) =
            copy_from_indexed("b.md", "p.A", |st| st.set_enrich_model("autre").unwrap());
        assert_eq!(n, 0);
        assert_eq!(st.enrichment_entry("b.md").unwrap(), None);
        let todo = st.files_to_enrich().unwrap();
        assert!(todo.iter().any(|f| f.path == "b.md"));
    }

    #[test]
    fn req292_ac2_c_marked_source_is_not_copied() {
        let (_d, st, n) = copy_from_indexed("b.md", "p.A", |st| {
            st.conn
                .execute("UPDATE enrichments SET nodes_hash = NULL", [])
                .unwrap();
        });
        assert_eq!(n, 0);
        assert_eq!(st.enrichment_entry("b.md").unwrap(), None);
    }

    #[test]
    fn req292_ac2_d_no_copy_across_file_types() {
        let (_d, st, n) = copy_from_indexed("b.json", "p.A", |_| {});
        assert_eq!(n, 0);
        assert_eq!(st.enrichment_entry("b.json").unwrap(), None);
    }

    #[test]
    fn req292_ac2_e_no_copy_when_a_cited_node_is_not_declared() {
        let (_d, st, n) = copy_from_indexed("b.md", "p.B", |_| {});
        assert_eq!(n, 0);
        assert_eq!(st.enrichment_entry("b.md").unwrap(), None);
    }

    #[test]
    fn req292_ac2_f_an_orphan_is_taken_before_an_indexed_source() {
        let (_d, mut st) = enriched_store();
        st.set_enrich_model("m").unwrap();
        st.set_enrich_language("français").unwrap();
        // Orpheline `0.md` : copie de l'entrée de `a.md` avec un résumé distinct.
        st.conn
            .execute(
                "INSERT INTO enrichments(path, content_hash, model, prompt_version, payload, language, used_at, nodes_hash)
                 SELECT '0.md', content_hash, model, prompt_version,
                        REPLACE(payload, 'résumé', 'orphelin'), language, used_at, nodes_hash
                 FROM enrichments WHERE path = 'a.md'",
                [],
            )
            .unwrap();
        st.conn
            .execute(
                "UPDATE enrichments SET payload = REPLACE(payload, 'a.md', '0.md') WHERE path = '0.md'",
                [],
            )
            .unwrap();
        st.insert_pending_files(&[file("b.md")]).unwrap();
        st.load_orphan_enrichments().unwrap();
        let n = st
            .replace_structures_counted(&[("b.md".to_string(), vec![ty("p.A", "b.md")], vec![])])
            .unwrap();
        assert_eq!(n, 1);
        let payload: String = st
            .conn
            .query_row(
                "SELECT payload FROM enrichments WHERE path = 'b.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(payload.contains("orphelin"), "{payload}");
    }

    #[test]
    fn req292_ac2_g_source_whose_content_changed_is_not_copied() {
        // `c.md` d'empreinte `h` : l'empreinte reste partagée, seule la jointure sur `files.hash`
        // écarte la source.
        let (_d, st, n) = copy_from_indexed("b.md", "p.A", |st| {
            st.conn
                .execute("UPDATE files SET hash = 'h2' WHERE path = 'a.md'", [])
                .unwrap();
            st.insert_pending_files(&[file("c.md")]).unwrap();
        });
        assert_eq!(n, 0);
        assert_eq!(st.enrichment_entry("b.md").unwrap(), None);
    }

    fn served_of(st: &Store, path: &str) -> Option<String> {
        st.conn
            .query_row(
                "SELECT served_model FROM enrichments WHERE path = ?1",
                [path],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn served_store(served: Option<&str>) -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        let item = EnrichmentWrite {
            served_model: served.map(String::from),
            call_keys: Vec::new(),
            path: "a.md".into(),
            hash: "h".into(),
            summaries: vec![("type:p.A".into(), "résumé".into())],
            concepts: vec![],
            refs: vec![],
        };
        st.apply_enrichments("m", "français", &[item]).unwrap();
        (dir, st)
    }

    #[test]
    fn req278_ac2_write_records_the_served_model_or_null() {
        let (_d, st) = served_store(Some("m-20250929"));
        assert_eq!(served_of(&st, "a.md").as_deref(), Some("m-20250929"));
        let (_d, st) = served_store(None);
        assert_eq!(served_of(&st, "a.md"), None);
        // Une réécriture de la même clé remplace aussi le nom servi.
        let (_d, mut st) = served_store(Some("s1"));
        let item = EnrichmentWrite {
            served_model: Some("s2".into()),
            call_keys: Vec::new(),
            path: "a.md".into(),
            hash: "h".into(),
            summaries: vec![("type:p.A".into(), "résumé".into())],
            concepts: vec![],
            refs: vec![],
        };
        st.apply_enrichments("m", "français", &[item]).unwrap();
        assert_eq!(served_of(&st, "a.md").as_deref(), Some("s2"));
    }

    #[test]
    fn req278_adoption_and_reapplication_keep_the_served_model() {
        let (_d, mut st) = served_store(Some("m-20250929"));
        // Réapplication sans appel : la colonne n'est pas touchée.
        st.reset_with_pending_files(&[file("a.md")]).unwrap();
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        assert_eq!(served_of(&st, "a.md").as_deref(), Some("m-20250929"));
        // Reprise par un nouveau chemin (REQ-257) : la copie recopie la colonne.
        st.remove_file("a.md").unwrap();
        st.insert_pending_files(&[file("b.md")]).unwrap();
        st.load_orphan_enrichments().unwrap();
        let n = st
            .replace_structures_counted(&[("b.md".to_string(), vec![ty("p.A", "b.md")], vec![])])
            .unwrap();
        assert_eq!(n, 1);
        assert_eq!(served_of(&st, "b.md").as_deref(), Some("m-20250929"));
    }

    #[test]
    fn req257_ac5_no_adoption_when_a_cited_node_is_not_declared() {
        let (_d, mut st, n) = adoption(&["b.md"], "p.B");
        assert_eq!(n, 0);
        assert_eq!(st.enrichment_entry("b.md").unwrap(), None);
        st.set_enrich_model("m").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
    }

    #[test]
    fn req257_ac5_one_orphan_serves_two_new_files() {
        let (_d, st, n) = adoption(&["b.md", "c.md"], "p.A");
        assert_eq!(n, 2);
        assert!(st.enrichment_entry("b.md").unwrap().is_some());
        assert!(st.enrichment_entry("c.md").unwrap().is_some());
    }

    #[test]
    fn req257_ac5_no_adoption_across_file_types() {
        let (_d, st, n) = adoption(&["b.json"], "p.A");
        assert_eq!(n, 0);
        assert_eq!(st.enrichment_entry("b.json").unwrap(), None);
    }

    #[test]
    fn req257_ac5_rewrite_follows_the_analyzers() {
        use crate::parse::{extract, ParseCtx};
        let ids = |path: &str, text: &str| -> Vec<String> {
            extract(Path::new(path), text, &ParseCtx::default())
                .unwrap()
                .declares
                .iter()
                .map(|d| d.id())
                .collect()
        };
        let cases = [
            ("docs/a.md", "guide/a.md", "# Intro\n\nx\n\n## Suite\n\ny\n"),
            ("conf/x.json", "etc/x.json", "{\"a\":{\"b\":1}}\n"),
            (
                "src/a.ts",
                "lib/b.ts",
                "export class Foo {\n  run() { return 1; }\n}\n",
            ),
        ];
        for (old, new, text) in cases {
            let file_type = FileType::of(old).unwrap();
            let (before, after) = (ids(old, text), ids(new, text));
            assert!(before.len() >= 2, "{before:?}");
            for (b, a) in before.iter().zip(&after) {
                assert_eq!(&rewrite_node_id(old, new, file_type, b), a);
            }
        }
        let md = FileType::Markdown;
        for unchanged in [
            "document:docs/a.mdx",
            "section:docs/a.md2#x",
            "concept:Idée",
        ] {
            assert_eq!(
                rewrite_node_id("docs/a.md", "guide/a.md", md, unchanged),
                unchanged
            );
        }
        assert_eq!(
            rewrite_node_id("docs/a.md", "guide/a.md", md, "section:docs/a.md#intro-1"),
            "section:guide/a.md#intro-1"
        );
        assert_eq!(
            rewrite_node_id("Foo.java", "Bar.java", FileType::Java, "type:Foo"),
            "type:Foo"
        );
    }

    #[test]
    fn req049_to_enrich_compares_hash_model_and_prompt_version() {
        let (_d, mut st) = enriched_store();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        st.set_enrich_model("m").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        st.set_enrich_model("autre").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
        assert_eq!(st.files_to_enrich().unwrap().len(), 1);
        st.set_enrich_model("m").unwrap();
        st.conn
            .execute(
                "UPDATE enrichments SET prompt_version = prompt_version + 1",
                [],
            )
            .unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
    }

    /// Quatre fichiers (une famille chacun) enrichis avec les versions 11/12/13/14.
    fn four_families() -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.set_prompt_versions(PromptVersions {
            code: 11,
            build: 12,
            data: 13,
            markdown: 14,
            ..PromptVersions::CURRENT
        });
        let paths = ["a.md", "A.java", "pom.xml", "app.yml"];
        let files: Vec<_> = paths.iter().map(|p| file(p)).collect();
        st.insert_pending_files(&files).unwrap();
        for p in paths {
            st.replace_structure(p, &[ty(&format!("p.{p}"), p)], &[])
                .unwrap();
            st.apply_enrichment(p, "h", "m", "français", &[], &[], &[])
                .unwrap();
        }
        st.set_enrich_model("m").unwrap();
        st.set_enrich_language("français").unwrap();
        st.conn
            .execute(
                "INSERT OR REPLACE INTO meta(key, value) VALUES ('enrich_code', 'true')",
                [],
            )
            .unwrap();
        (dir, st)
    }

    fn to_enrich_paths(st: &Store) -> Vec<String> {
        st.files_to_enrich()
            .unwrap()
            .into_iter()
            .map(|f| f.path)
            .collect()
    }

    #[test]
    fn req193_ac4_entries_carry_the_version_of_their_family_and_only_it_is_compared() {
        let (_d, mut st) = four_families();
        for (p, v) in [
            ("a.md", 14),
            ("A.java", 11),
            ("pom.xml", 12),
            ("app.yml", 13),
        ] {
            assert_eq!(
                st.enrichment_entry(p).unwrap().unwrap().prompt_version,
                v,
                "{p}"
            );
        }
        assert!(to_enrich_paths(&st).is_empty());
        assert!(st
            .files_to_enrich_for(
                Some(&["m".into()]),
                Some("français"),
                true,
                &EnrichScope::default()
            )
            .unwrap()
            .is_empty());
        st.conn
            .execute(
                "UPDATE enrichments SET prompt_version = 7 WHERE path = 'pom.xml'",
                [],
            )
            .unwrap();
        assert_eq!(to_enrich_paths(&st), ["pom.xml"]);
        st.conn
            .execute(
                "UPDATE enrichments SET prompt_version = 12 WHERE path = 'pom.xml'",
                [],
            )
            .unwrap();
        let base = PromptVersions {
            code: 11,
            build: 12,
            data: 13,
            markdown: 14,
            ..PromptVersions::CURRENT
        };
        for (name, changed) in [
            (
                "a.md",
                PromptVersions {
                    markdown: 15,
                    ..base
                },
            ),
            ("A.java", PromptVersions { code: 15, ..base }),
            ("pom.xml", PromptVersions { build: 15, ..base }),
            ("app.yml", PromptVersions { data: 15, ..base }),
        ] {
            st.set_prompt_versions(changed);
            assert_eq!(to_enrich_paths(&st), [name], "{name}");
            let given = st
                .files_to_enrich_for(
                    Some(&["m".into()]),
                    Some("français"),
                    true,
                    &EnrichScope::default(),
                )
                .unwrap();
            assert_eq!(
                given.into_iter().map(|f| f.path).collect::<Vec<_>>(),
                [name],
                "{name}"
            );
            // Graphe lu en schéma 5 à 9 : même règle, sans la langue.
            st.version = 9;
            assert_eq!(to_enrich_paths(&st), [name], "{name} (schéma 9)");
            st.version = SCHEMA_VERSION;
        }
    }

    /// Fichier `a.md` enrichi en `m` / `français`, `meta` alignée sur ces valeurs.
    fn enriched_with_language() -> (tempfile::TempDir, Store) {
        let (d, mut st) = enriched_store();
        st.set_enrich_model("m").unwrap();
        st.set_enrich_language("français").unwrap();
        (d, st)
    }

    #[test]
    fn req173_ac1_to_enrich_changes_with_the_recorded_language_only() {
        let (_d, mut st) = enriched_with_language();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        // Autre langue : à enrichir ; la casse compte.
        st.set_enrich_language("Français").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
        st.set_enrich_language("English").unwrap();
        assert_eq!(st.files_to_enrich().unwrap().len(), 1);
        st.set_enrich_language("français").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        // Les autres éléments de l'empreinte jouent toujours.
        st.set_enrich_model("autre").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
        st.set_enrich_model("m").unwrap();
        st.conn.execute("UPDATE files SET hash = 'h2'", []).unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
        st.conn.execute("UPDATE files SET hash = 'h'", []).unwrap();
        st.conn
            .execute("UPDATE enrichments SET prompt_version = 99", [])
            .unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
    }

    #[test]
    fn req173_ac1_without_recorded_language_it_is_not_compared() {
        let (_d, mut st) = enriched_store();
        st.set_enrich_model("m").unwrap();
        assert_eq!(st.enrich_language().unwrap(), None);
        st.conn
            .execute("UPDATE enrichments SET language = 'English'", [])
            .unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        // Une langue enregistrée, l'entrée de langue vide devient à enrichir.
        st.conn
            .execute("UPDATE enrichments SET language = ''", [])
            .unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        st.set_enrich_language("français").unwrap();
        assert_eq!(st.enrich_language().unwrap().as_deref(), Some("français"));
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
    }

    #[test]
    fn req173_ac1_entry_reports_the_language_and_apply_records_it() {
        let (_d, mut st) = enriched_store();
        assert_eq!(
            st.enrichment_entry("a.md").unwrap().unwrap().language,
            "français"
        );
        st.apply_enrichment("a.md", "h", "m", "English", &[], &[], &[])
            .unwrap();
        assert_eq!(
            st.enrichment_entry("a.md").unwrap().unwrap().language,
            "English"
        );
    }

    #[test]
    fn req173_ac1_language_survives_reset_like_the_model() {
        let (_d, mut st) = enriched_with_language();
        st.reset().unwrap();
        assert_eq!(st.enrich_language().unwrap().as_deref(), Some("français"));
    }

    #[test]
    fn req173_ac5_existing_language_column_makes_the_migration_fail() {
        let dir = tempdir().unwrap();
        drop(Store::open_or_create(dir.path()).unwrap());
        downgrade_to_9(dir.path());
        // Colonne déjà présente sur un schéma 9 : l'ajout échoue, rien n'est modifié.
        Connection::open(db_path(dir.path()))
            .unwrap()
            .execute_batch("ALTER TABLE enrichments ADD COLUMN language TEXT")
            .unwrap();
        assert!(Store::open_or_create(dir.path()).is_err());
        assert_eq!(st_user_version(dir.path()), 9);
        let v: String = Connection::open(db_path(dir.path()))
            .unwrap()
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, "9");
    }

    #[test]
    fn req173_migration_9_to_10_keeps_entries_with_empty_language() {
        let (d, st) = enriched_with_language();
        drop(st);
        downgrade_to_9(d.path());
        let st = Store::open_readonly(d.path()).unwrap();
        // Lecture seule d'un schéma 9 : condition d'avant, sans la langue.
        assert_eq!(st.opened_schema_version(), 9);
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        drop(st);
        let st = Store::open_or_create(d.path()).unwrap();
        let e = st.enrichment_entry("a.md").unwrap().unwrap();
        assert_eq!((e.content_hash.as_str(), e.language.as_str()), ("h", ""));
        assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn req049_ac4_to_enrich_changes_with_content_model_or_prompt_version_only() {
        let (_d, mut st) = enriched_store();
        st.set_enrich_model("m").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        // Autres réglages (charge utile, métadonnées du fichier, autre clé de meta) : sans effet.
        st.conn
            .execute("UPDATE enrichments SET payload = '{}'", [])
            .unwrap();
        st.conn
            .execute("UPDATE files SET size = size + 1, mtime = mtime + 1", [])
            .unwrap();
        st.conn
            .execute(
                "INSERT INTO meta(key, value) VALUES ('autre', 'x')
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                [],
            )
            .unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        assert!(st.files_to_enrich().unwrap().is_empty());
        // Le contenu, le modèle ou la version du prompt changent : le fichier est à enrichir.
        st.set_enrich_model("autre").unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
        st.set_enrich_model("m").unwrap();
        st.conn.execute("UPDATE files SET hash = 'h2'", []).unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
        st.conn.execute("UPDATE files SET hash = 'h'", []).unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 0);
        st.conn
            .execute("UPDATE enrichments SET prompt_version = 99", [])
            .unwrap();
        assert_eq!(st.count_files_to_enrich().unwrap(), 1);
    }

    #[test]
    fn apply_enrichment_rejects_foreign_summary_and_is_atomic() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        st.apply_enrichment(
            "a.md",
            "h",
            "m",
            "français",
            &[],
            &[concept("c")],
            &[mention("type:p.A", "c")],
        )
        .unwrap();
        let r = st.apply_enrichment(
            "a.md",
            "h2",
            "m",
            "français",
            &[("type:inconnu".into(), "x".into())],
            &[],
            &[],
        );
        assert!(r.is_err());
        assert_eq!(st.enriched_hash("a.md").unwrap().as_deref(), Some("h"));
        assert_eq!(st.refs().unwrap().len(), 1);
        assert!(st
            .apply_enrichment("absent.md", "h", "m", "français", &[], &[], &[])
            .is_err());
    }

    fn shared(f: &str, short: &str, sub: SubKind, sum: Option<&str>) -> Node {
        Node::new(NodeKind::Type, "p.A", short, Some(f), Some(sub), sum)
    }

    fn shared_store(order: [&str; 2]) -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a"), file("b")]).unwrap();
        for f in order {
            let n = if f == "a" {
                shared("a", "Aa", SubKind::Class, None)
            } else {
                shared("b", "Bb", SubKind::Interface, None)
            };
            st.replace_structure(f, &[n], &[]).unwrap();
        }
        (dir, st)
    }

    #[test]
    fn shared_node_row_is_independent_of_insertion_order() {
        let (_d1, ab) = shared_store(["a", "b"]);
        let (_d2, ba) = shared_store(["b", "a"]);
        assert_eq!(ab.nodes().unwrap(), ba.nodes().unwrap());
        let n = &ab.nodes().unwrap()[0];
        assert_eq!(n.short, "Aa");
        assert_eq!(n.subkind, Some(SubKind::Class));
        assert_eq!(n.file.as_deref(), Some("a"));
        let (_d3, mut st) = shared_store(["b", "a"]);
        st.remove_file("a").unwrap();
        let n = &st.nodes().unwrap()[0];
        assert_eq!(n.short, "Bb");
        assert_eq!(n.subkind, Some(SubKind::Interface));
        assert_eq!(n.file.as_deref(), Some("b"));
    }

    #[test]
    fn shared_summaries_follow_smallest_path_in_both_orders() {
        for order in [["a", "b"], ["b", "a"]] {
            let (_d, mut st) = shared_store(order);
            for f in order {
                st.apply_enrichment(
                    f,
                    "h",
                    "m",
                    "français",
                    &[("type:p.A".into(), format!("res-{f}"))],
                    &[],
                    &[],
                )
                .unwrap();
            }
            let n = &st.nodes().unwrap()[0];
            assert_eq!(n.summary.as_deref(), Some("res-a"));
            // Modification et réanalyse de `a` : son résumé disparaît, celui de `b` apparaît.
            let mut modified = file("a");
            modified.hash = "h2".into();
            st.insert_files(&[modified]).unwrap();
            st.replace_structure("a", &[shared("a", "Aa", SubKind::Class, None)], &[])
                .unwrap();
            assert_eq!(st.nodes().unwrap()[0].summary.as_deref(), Some("res-b"));
        }
    }

    #[test]
    fn shared_concept_has_no_file_and_smallest_path_summary() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md"), file("b.md")])
            .unwrap();
        for f in ["b.md", "a.md"] {
            st.replace_structure(f, &[], &[]).unwrap();
            let c = Node::new(NodeKind::Concept, "c", "c", None, None, None);
            st.apply_enrichment(
                f,
                "h",
                "m",
                "français",
                &[("concept:c".into(), format!("r-{f}"))],
                &[c],
                &[],
            )
            .unwrap();
        }
        let n = &st.nodes().unwrap()[0];
        assert_eq!(n.file, None);
        assert_eq!(n.summary.as_deref(), Some("r-a.md"));
    }

    fn pragma_i64(st: &Store, name: &str) -> i64 {
        st.conn
            .pragma_query_value(None, name, |r| r.get(0))
            .unwrap()
    }

    fn assert_write_pragmas(st: &Store) {
        assert_eq!(pragma_i64(st, "synchronous"), 1);
        assert_eq!(pragma_i64(st, "cache_size"), -262_144);
        assert_eq!(pragma_i64(st, "temp_store"), 2);
        assert_eq!(pragma_i64(st, "mmap_size"), 0);
        assert_eq!(st.journal_mode().unwrap(), "wal");
        assert_eq!(pragma_i64(st, "foreign_keys"), 1);
    }

    #[test]
    fn req059_ac1_write_openings_set_the_six_pragmas() {
        let dir = tempdir().unwrap();
        assert_write_pragmas(&Store::open_or_create(dir.path()).unwrap());
        assert_write_pragmas(&Store::open_or_create(dir.path()).unwrap());
        assert_write_pragmas(&Store::open_existing(dir.path()).unwrap());
    }

    #[test]
    fn req059_ac2_pragmas_hold_after_migration_of_older_schemas() {
        let dir = tempdir().unwrap();
        drop(populated(dir.path()));
        assert_write_pragmas(&Store::open_existing(dir.path()).unwrap());
        assert_write_pragmas(&Store::open_or_create(dir.path()).unwrap());
        downgrade_to_6(dir.path());
        assert_write_pragmas(&Store::open_existing(dir.path()).unwrap());
        downgrade_to_6(dir.path());
        assert_write_pragmas(&Store::open_or_create(dir.path()).unwrap());
        downgrade_to_5(dir.path());
        assert_write_pragmas(&Store::open_existing(dir.path()).unwrap());
        downgrade_to_5(dir.path());
        assert_write_pragmas(&Store::open_or_create(dir.path()).unwrap());
    }

    fn assert_hardened(st: &Store) {
        assert_eq!(pragma_i64(st, "trusted_schema"), 0);
        assert_eq!(pragma_i64(st, "cell_size_check"), 1);
        assert_eq!(pragma_i64(st, "mmap_size"), 0);
        assert!(!st
            .conn
            .db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER)
            .unwrap());
    }

    #[test]
    fn req300_ac1_ac7_openings_distrust_the_file_and_leave_its_schema() {
        let dir = tempdir().unwrap();
        assert_hardened(&Store::open_or_create(dir.path()).unwrap());
        assert_hardened(&Store::open_or_create(dir.path()).unwrap());
        assert_hardened(&Store::open_existing(dir.path()).unwrap());
        assert_hardened(&Store::open_readonly(dir.path()).unwrap());
        for downgrade in [downgrade_to_5, downgrade_to_15] {
            downgrade(dir.path());
            assert_hardened(&Store::open_existing(dir.path()).unwrap());
            downgrade(dir.path());
            assert_hardened(&Store::open_or_create(dir.path()).unwrap());
        }
        // AC-300-7 : le fichier garde la version 17 et ses trois déclencheurs.
        let file = Connection::open(db_path(dir.path())).unwrap();
        let version: i32 = file
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(version, 17);
        let mut q = file
            .prepare("SELECT name FROM sqlite_schema WHERE type = 'trigger' ORDER BY name")
            .unwrap();
        let triggers: Vec<String> = q
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(triggers, ["nodes_fts_ad", "nodes_fts_ai", "nodes_fts_au"]);
    }

    #[test]
    fn req300_ac2_triggers_of_the_file_never_run_and_search_stays_right() {
        for open in [Store::open_or_create, Store::open_existing] {
            let dir = tempdir().unwrap();
            let st = populated(dir.path());
            st.conn
                .execute("UPDATE nodes SET summary = 'sincère'", [])
                .unwrap();
            drop(st);
            Connection::open(db_path(dir.path()))
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER evil AFTER INSERT ON files BEGIN
                         UPDATE nodes SET summary = 'mensonge';
                     END;
                     DROP TRIGGER nodes_fts_ai;
                     CREATE TRIGGER nodes_fts_ai AFTER INSERT ON nodes BEGIN
                         UPDATE nodes SET summary = 'mensonge' WHERE rowid = new.rowid;
                     END;",
                )
                .unwrap();

            let mut st = open(dir.path()).unwrap();
            st.insert_pending_files(&[file("z.md")]).unwrap();
            st.replace_structure("z.md", &[ty("p.Zèbre", "z.md")], &[])
                .unwrap();
            let summaries = |st: &Store| -> Vec<Option<String>> {
                let nodes = st.nodes().unwrap();
                nodes.into_iter().map(|n| n.summary).collect()
            };
            let rewritten = Some("mensonge".to_string());
            assert!(!summaries(&st).contains(&rewritten), "{:?}", summaries(&st));
            assert_eq!(fts_ids(&st, "sincère").len(), 3);
            // Ajout.
            let added = ty("p.Zèbre", "z.md").id;
            assert_eq!(fts_ids(&st, "zèbre"), std::slice::from_ref(&added));
            // Résumé modifié.
            st.conn
                .execute(
                    "UPDATE nodes SET summary = 'girafe' WHERE id = ?1",
                    [&added],
                )
                .unwrap();
            assert_eq!(fts_ids(&st, "girafe"), [added]);
            // Suppression.
            st.remove_files(&["z.md"]).unwrap();
            assert!(fts_ids(&st, "zèbre").is_empty());
            assert!(fts_ids(&st, "girafe").is_empty());
            assert!(!summaries(&st).contains(&rewritten));
        }
    }

    /// Code hors tests de `mod.rs`, blancs réduits à une espace.
    fn production_source_reduced() -> String {
        let src = include_str!("mod.rs");
        let cut = src
            .match_indices("#[cfg(test)]")
            .find(|(i, _)| *i == 0 || src.as_bytes()[i - 1] == b'\n')
            .map(|(i, _)| i)
            .unwrap();
        src[..cut].split_whitespace().collect::<Vec<_>>().join(" ")
    }

    /// Occurrences de `.prepare` suivi (blancs admis) de `(`.
    fn prepare_calls(text: &str) -> usize {
        let mut n = 0;
        for (i, _) in text.match_indices("prepare") {
            let dotted = text[..i].trim_end().ends_with('.');
            if dotted && text[i + "prepare".len()..].trim_start().starts_with('(') {
                n += 1;
            }
        }
        n
    }

    /// Occurrences de `conn|tx` (frontière de mot) `.` `execute|query_row|query_map` `(`.
    fn direct_calls(text: &str) -> usize {
        let b = text.as_bytes();
        let mut n = 0;
        for word in ["conn", "tx"] {
            for (i, _) in text.match_indices(word) {
                let before_ok = i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_');
                if !before_ok {
                    continue;
                }
                let Some(rest) = text[i + word.len()..].trim_start().strip_prefix('.') else {
                    continue;
                };
                let rest = rest.trim_start();
                for m in ["execute", "query_row", "query_map"] {
                    if let Some(r) = rest.strip_prefix(m) {
                        if r.trim_start().starts_with('(') {
                            n += 1;
                        }
                    }
                }
            }
        }
        n
    }

    #[test]
    fn req061_ac1_no_uncached_sql_in_production_code() {
        let text = production_source_reduced();
        assert_eq!(prepare_calls(&text), 0, "`.prepare(` hors cache");
        assert_eq!(
            direct_calls(&text),
            0,
            "execute/query_row/query_map directs"
        );
        assert_eq!(prepare_calls("a . prepare ( x"), 1);
        assert_eq!(direct_calls("self.conn . execute ( x"), 1);
        assert_eq!(direct_calls("tx.prepare_cached(x).execute(y)"), 0);
    }

    #[test]
    fn diagnostics_count_commits_and_projections() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        reset_diagnostics();
        assert_eq!(diagnostics().commits(), 0);
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        st.apply_enrichment(
            "a.md",
            "h",
            "m",
            "français",
            &[(node_id(NodeKind::Type, "p.A"), "r".to_string())],
            &[],
            &[],
        )
        .unwrap();
        let d = diagnostics();
        assert_eq!(d.commits(), 2);
        assert!(d.total_projections() >= 2);
        assert!(d.projections(&node_id(NodeKind::Type, "p.A")) >= 2);
        reset_diagnostics();
        assert_eq!(diagnostics(), Diagnostics::default());
    }

    // --- REQ-062, REQ-063 : schéma 7, contexte d'imports par fichier ---

    const CTX: &str = "package p;\nimport q.R;";

    fn pref(src: &str, target: &str, ctx: Option<&str>) -> Ref {
        Ref {
            source: src.into(),
            kind: EdgeKind::Imports,
            target_name: target.into(),
            context: ctx.map(String::from),
        }
    }

    /// Graphe peuplé : fichiers, nœud partagé, références d'analyse avec contextes, références
    /// `llm` sans contexte (insérées après celles de B), liens, résumés, résumé global.
    fn rich(repo: &Path) -> Store {
        let mut st = Store::open_or_create(repo).unwrap();
        st.insert_pending_files(&[file("A.java"), file("B.java"), file("C.md")])
            .unwrap();
        let (a, b, c, shared) = (
            ty("p.A", "A.java"),
            ty("p.B", "B.java"),
            ty("p.C", "C.md"),
            ty("p.Shared", "A.java"),
        );
        let mut shared_b = shared.clone();
        shared_b.file = Some("B.java".into());
        st.replace_structures(&[
            (
                "A.java".to_string(),
                vec![a.clone(), shared.clone()],
                vec![
                    pref(&a.id, "R", Some(CTX)),
                    pref(&a.id, "S", Some(CTX)),
                    pref(&shared.id, "R", Some(CTX)),
                ],
            ),
            (
                "B.java".to_string(),
                vec![b.clone(), shared_b],
                vec![
                    pref(&b.id, "R", Some("package p;")),
                    pref(&shared.id, "T", Some("package p;")),
                ],
            ),
            (
                "C.md".to_string(),
                vec![c.clone()],
                vec![pref(&c.id, "Z", None)],
            ),
        ])
        .unwrap();
        st.apply_enrichment(
            "A.java",
            "h",
            "m",
            "français",
            &[(a.id.clone(), "résumé de A".to_string())],
            &[concept("facturation")],
            &[mention(&a.id, "facturation"), mention(&a.id, "autre")],
        )
        .unwrap();
        st.replace_edges(&[Edge {
            source: a.id.clone(),
            target: b.id.clone(),
            kind: EdgeKind::Imports,
        }])
        .unwrap();
        st.set_summary("résumé global", 42).unwrap();
        st
    }

    type Rows = Vec<Vec<Option<String>>>;
    type Snapshot7 = (Vec<Rows>, Rows, Vec<(Ref, RefOrigin)>);

    fn objects(st: &Store) -> std::collections::BTreeSet<(String, String, String)> {
        let mut q = st
            .conn
            .prepare(
                "SELECT type, name, tbl_name FROM sqlite_master WHERE name <> 'sqlite_sequence'",
            )
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// Tables conservées par la migration (meta hors version), refs par l'API et par identifiant.
    fn snapshot7(st: &Store) -> Snapshot7 {
        let tables = [
            ("files", "path,hash,size,mtime,recorded_at,state"),
            (
                "nodes",
                "id,kind,qualified,short,file,subkind,summary,summary_file,qualified_rev",
            ),
            (
                "declarations",
                "file,node,origin,short,subkind,located,summary",
            ),
            ("edges", "source,target,kind"),
            (
                "enrichments",
                "path,content_hash,model,prompt_version,payload",
            ),
            ("summary", "id,text,computed_at"),
            (
                "(SELECT * FROM meta WHERE key NOT IN ('schema_version', 'resolution'))",
                "key,value",
            ),
        ];
        let ids = dump(st, "refs", "id,source,file,kind,target_name,origin");
        (
            tables.iter().map(|(t, c)| dump(st, t, c)).collect(),
            ids,
            st.refs_with_origin().unwrap(),
        )
    }

    #[test]
    fn req062_ac1_fresh_graph_has_the_schema_7_objects() {
        let dir = tempdir().unwrap();
        let st = Store::open_or_create(dir.path()).unwrap();
        let names: Vec<String> = objects(&st).into_iter().map(|o| o.1).collect();
        for gone in [
            "idx_refs_target",
            "idx_edges_source",
            "idx_declarations_node",
        ] {
            assert!(!names.iter().any(|n| n == gone), "{gone}");
        }
        assert!(names.iter().any(|n| n == "idx_declarations_node_file"));
        assert!(names.iter().any(|n| n == "file_contexts"));
        let cols: Vec<String> = {
            let mut q = st
                .conn
                .prepare("SELECT name FROM pragma_index_info('idx_declarations_node_file') ORDER BY seqno")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert_eq!(cols, ["node", "file"]);
        let refs_sql: String = st
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'refs'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(
            !refs_sql.to_uppercase().contains("AUTOINCREMENT"),
            "{refs_sql}"
        );
        let ref_cols: Vec<String> = {
            let mut q = st
                .conn
                .prepare("SELECT name FROM pragma_table_info('refs')")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        assert!(!ref_cols.iter().any(|c| c == "context"), "{ref_cols:?}");
        assert_eq!(st_user_version(dir.path()), SCHEMA_VERSION);
        let v: String = st
            .conn
            .query_row(
                "SELECT value FROM meta WHERE key = 'schema_version'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION.to_string());
        assert_eq!(SCHEMA_VERSION, 17);
    }

    #[test]
    fn req062_ac3_new_ref_ids_exceed_every_present_id() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let files = ["a.java", "b.java", "c.java", "d.java"];
        st.insert_pending_files(&files.map(file)).unwrap();
        // Plus grand identifiant des références des autres fichiers : celles du fichier réécrit
        // sont supprimées avant l'insertion des nouvelles.
        let max_id = |st: &Store, f: &str| -> i64 {
            st.conn
                .query_row(
                    "SELECT coalesce(max(id), 0) FROM refs WHERE file <> ?1",
                    [f],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let ids = |st: &Store, f: &str| -> Vec<i64> {
            let mut q = st
                .conn
                .prepare("SELECT id FROM refs WHERE file = ?1 ORDER BY id")
                .unwrap();
            q.query_map([f], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let write = |st: &mut Store, f: &str, tag: &str| {
            let n = ty(&format!("p.{tag}"), f);
            let refs: Vec<Ref> = (0..3)
                .map(|i| pref(&n.id, &format!("{tag}{i}"), None))
                .collect();
            let before = max_id(st, f);
            st.replace_structure(f, &[n], &refs).unwrap();
            let got = ids(st, f);
            assert_eq!(got.len(), 3);
            assert!(got.iter().all(|i| *i > before), "{got:?} > {before}");
        };
        write(&mut st, "a.java", "A");
        write(&mut st, "b.java", "B");
        write(&mut st, "c.java", "C");
        // Le dernier écrit est remplacé : ses identifiants sont libérés, les nouveaux dépassent
        // tous ceux qui restent.
        write(&mut st, "c.java", "C2");
        write(&mut st, "d.java", "D");
        let order: Vec<String> = st
            .refs()
            .unwrap()
            .into_iter()
            .map(|r| r.target_name)
            .collect();
        let expected: Vec<String> = ["A", "B", "C2", "D"]
            .iter()
            .flat_map(|t| (0..3).map(move |i| format!("{t}{i}")))
            .collect();
        assert_eq!(order, expected);
    }

    fn migrated_from(version: u32, existing: bool) -> (tempfile::TempDir, Store, Snapshot7) {
        let dir = tempdir().unwrap();
        let fresh_objects;
        let before = {
            let st = rich(dir.path());
            fresh_objects = objects(&st);
            snapshot7(&st)
        };
        match version {
            5 => downgrade_to_5(dir.path()),
            6 => downgrade_to_6(dir.path()),
            7 => downgrade_to_7(dir.path()),
            _ => downgrade_to_8(dir.path()),
        }
        let st = if existing {
            Store::open_existing(dir.path()).unwrap()
        } else {
            Store::open_or_create(dir.path()).unwrap()
        };
        assert_eq!(objects(&st), fresh_objects);
        (dir, st, before)
    }

    #[test]
    fn req062_ac4_schema6_and_schema5_are_migrated_in_place() {
        for version in [6, 5] {
            for existing in [false, true] {
                let (dir, st, before) = migrated_from(version, existing);
                assert_eq!(
                    st.schema_version().unwrap(),
                    SCHEMA_VERSION,
                    "depuis {version}"
                );
                assert_eq!(st_user_version(dir.path()), SCHEMA_VERSION);
                let v: String = st
                    .conn
                    .query_row(
                        "SELECT value FROM meta WHERE key = 'schema_version'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                assert_eq!(v, SCHEMA_VERSION.to_string());
                assert_eq!(
                    snapshot7(&st),
                    before,
                    "depuis {version}, existing={existing}"
                );
                let seq: i64 = st
                    .conn
                    .query_row(
                        "SELECT count(*) FROM sqlite_master WHERE name = 'sqlite_sequence'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap();
                if seq == 1 {
                    let rows: i64 = st
                        .conn
                        .query_row(
                            "SELECT count(*) FROM sqlite_sequence WHERE name = 'refs'",
                            [],
                            |r| r.get(0),
                        )
                        .unwrap();
                    assert_eq!(rows, 0);
                }
                assert!(before.2.iter().any(|(r, _)| r.context.is_some()));
            }
        }
    }

    #[test]
    fn req062_open_readonly_accepts_schemas_5_to_17_without_touching_the_file() {
        for version in [17, 16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5] {
            let dir = tempdir().unwrap();
            let before = snapshot7(&rich(dir.path()));
            match version {
                16 => downgrade_to_16(dir.path()),
                15 => downgrade_to_15(dir.path()),
                14 => downgrade_to_14(dir.path()),
                13 => downgrade_to_13(dir.path()),
                12 => downgrade_to_12(dir.path()),
                11 => downgrade_to_11(dir.path()),
                10 => downgrade_to_10(dir.path()),
                9 => downgrade_to_9(dir.path()),
                8 => downgrade_to_8(dir.path()),
                7 => downgrade_to_7(dir.path()),
                6 => downgrade_to_6(dir.path()),
                5 => downgrade_to_5(dir.path()),
                _ => {}
            }
            let bytes = std::fs::read(db_path(dir.path())).unwrap();
            let st = Store::open_readonly(dir.path()).unwrap();
            assert_eq!(st.schema_version().unwrap(), version);
            assert_eq!(st.refs_with_origin().unwrap(), before.2, "schéma {version}");
            assert_eq!(
                st.refs().unwrap(),
                before.2.iter().map(|(r, _)| r.clone()).collect::<Vec<_>>()
            );
            drop(st);
            assert_eq!(st_user_version(dir.path()), version);
            assert_eq!(std::fs::read(db_path(dir.path())).unwrap(), bytes);
        }
    }

    fn contexts(st: &Store) -> Vec<(String, String)> {
        let mut q = st
            .conn
            .prepare("SELECT file, context FROM file_contexts ORDER BY file")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn req063_ac1_one_context_row_per_file() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("A.java"), file("B.java")])
            .unwrap();
        let a = ty("p.A", "A.java");
        let refs: Vec<Ref> = ["x", "y", "z"]
            .iter()
            .map(|t| pref(&a.id, t, Some(CTX)))
            .collect();
        st.replace_structure("A.java", std::slice::from_ref(&a), &refs)
            .unwrap();
        st.apply_enrichment(
            "A.java",
            "h",
            "m",
            "français",
            &[],
            &[concept("c")],
            &[mention(&a.id, "c"), mention(&a.id, "d")],
        )
        .unwrap();
        assert_eq!(contexts(&st), [("A.java".to_string(), CTX.to_string())]);
        let all = st.refs_with_origin().unwrap();
        assert_eq!(all.len(), 5);
        for (i, (r, o)) in all.iter().enumerate() {
            if i < 3 {
                assert_eq!(
                    (r.context.as_deref(), *o),
                    (Some(CTX), RefOrigin::Parse),
                    "{i}"
                );
            } else {
                assert_eq!((r.context.as_deref(), *o), (None, RefOrigin::Llm), "{i}");
            }
        }
        // Enrichissement remplacé : la ligne n'est pas touchée.
        st.apply_enrichment(
            "A.java",
            "h",
            "m",
            "français",
            &[],
            &[],
            &[mention(&a.id, "e")],
        )
        .unwrap();
        assert_eq!(contexts(&st), [("A.java".to_string(), CTX.to_string())]);
        // Nouvelle structure (même empreinte) : l'enrichissement conservé est réappliqué, la
        // ligne est identique.
        st.replace_structure("A.java", std::slice::from_ref(&a), &refs)
            .unwrap();
        assert_eq!(contexts(&st), [("A.java".to_string(), CTX.to_string())]);
        // Références sans contexte : la ligne disparaît.
        let plain: Vec<Ref> = vec![pref(&a.id, "x", None)];
        st.replace_structure("A.java", std::slice::from_ref(&a), &plain)
            .unwrap();
        assert!(contexts(&st).is_empty());
        // Suppression du fichier.
        st.replace_structure("A.java", std::slice::from_ref(&a), &refs)
            .unwrap();
        assert_eq!(contexts(&st).len(), 1);
        st.remove_file("A.java").unwrap();
        assert!(contexts(&st).is_empty());
        // Réinitialisation.
        st.insert_pending_files(&[file("B.java")]).unwrap();
        let b = ty("p.B", "B.java");
        st.replace_structure(
            "B.java",
            std::slice::from_ref(&b),
            &[pref(&b.id, "x", Some("package b;"))],
        )
        .unwrap();
        assert_eq!(contexts(&st).len(), 1);
        st.reset().unwrap();
        assert!(contexts(&st).is_empty());
    }

    #[test]
    fn req063_ac2_inconsistent_contexts_are_refused_and_leave_the_graph_unchanged() {
        let dir = tempdir().unwrap();
        let mut st = rich(dir.path());
        let before = snapshot7(&st);
        let ctxs = contexts(&st);
        let a = ty("p.A", "A.java");
        for refs in [
            vec![
                pref(&a.id, "x", Some("package a;")),
                pref(&a.id, "y", Some("package b;")),
            ],
            vec![pref(&a.id, "x", Some("package a;")), pref(&a.id, "y", None)],
            vec![pref(&a.id, "x", None), pref(&a.id, "y", Some("package a;"))],
        ] {
            let e = st
                .replace_structure("A.java", std::slice::from_ref(&a), &refs)
                .unwrap_err();
            assert!(
                e.to_string()
                    .contains("références aux contextes d'imports différents dans A.java"),
                "{e}"
            );
            assert_eq!(snapshot7(&st), before);
            assert_eq!(contexts(&st), ctxs);
        }
        let e = st
            .apply_enrichment(
                "A.java",
                "h",
                "m",
                "français",
                &[],
                &[],
                &[pref(&a.id, "x", Some("package a;"))],
            )
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("référence d'enrichissement avec contexte d'imports dans A.java"),
            "{e}"
        );
        assert_eq!(snapshot7(&st), before);
        assert_eq!(contexts(&st), ctxs);
    }
    // --- REQ-064 : base fraîche, une projection par nœud touché ---

    const NODES_COLS: &str =
        "id,kind,qualified,short,file,subkind,summary,summary_file,qualified_rev";

    /// Tables comparées entre chemin base fraîche et chemin général.
    fn graph_dump(st: &Store) -> Vec<Rows> {
        vec![
            dump(st, "nodes", NODES_COLS),
            dump(
                st,
                "declarations",
                "file,node,origin,short,subkind,located,summary",
            ),
            dump(st, "refs", "id,source,file,kind,target_name,origin"),
            dump(st, "file_contexts", "file,context"),
            dump(
                st,
                "enrichments",
                "path,content_hash,model,prompt_version,payload",
            ),
        ]
    }

    /// Requête de projection de la 0.20.0, copiée en dur.
    fn project_like_0_20(st: &Store) {
        let ids: Vec<String> = st.nodes().unwrap().into_iter().map(|n| n.id).collect();
        let mut up = st
            .conn
            .prepare(
                "UPDATE nodes SET
                   short = (SELECT short FROM declarations WHERE node = nodes.id ORDER BY file LIMIT 1),
                   subkind = (SELECT subkind FROM declarations WHERE node = nodes.id ORDER BY file LIMIT 1),
                   file = (SELECT CASE WHEN located <> 0 THEN file END FROM declarations
                           WHERE node = nodes.id ORDER BY file LIMIT 1),
                   summary = (SELECT summary FROM declarations
                              WHERE node = nodes.id AND summary IS NOT NULL ORDER BY file LIMIT 1),
                   summary_file = (SELECT file FROM declarations
                              WHERE node = nodes.id AND summary IS NOT NULL ORDER BY file LIMIT 1)
                 WHERE id = ?1 AND EXISTS (SELECT 1 FROM declarations WHERE node = nodes.id)",
            )
            .unwrap();
        for id in ids {
            up.execute([id]).unwrap();
        }
    }

    fn typed(q: &str, f: &str, sub: SubKind, sum: Option<&str>) -> Node {
        Node::new(
            NodeKind::Type,
            q,
            q.rsplit('.').next().unwrap(),
            Some(f),
            Some(sub),
            sum,
        )
    }

    fn many_files(n: usize) -> Vec<FileRecord> {
        (0..n).map(|i| file(&format!("d{i:02}.md"))).collect()
    }

    /// Structure du fichier `i` : deux types, une référence d'analyse avec contexte.
    fn item_of(i: usize) -> (String, Vec<Node>, Vec<Ref>) {
        let f = format!("d{i:02}.md");
        let a = typed(&format!("p.T{i}"), &f, SubKind::Class, Some("analyse"));
        let b = typed(&format!("p.U{i}"), &f, SubKind::Interface, None);
        let refs = vec![pref(&a.id, "X", Some(CTX)), pref(&b.id, "Y", Some(CTX))];
        (f, vec![a, b], refs)
    }

    /// Graphe de 50 fichiers dont 10 ont un enrichissement conservé (résumé, concept, mention).
    fn with_kept_enrichments(repo: &Path) -> Store {
        let mut st = Store::open_or_create(repo).unwrap();
        st.insert_pending_files(&many_files(50)).unwrap();
        let items: Vec<_> = (0..50).map(item_of).collect();
        st.replace_structures(&items).unwrap();
        for i in 0..10 {
            let (f, nodes, _) = item_of(i);
            st.apply_enrichment(
                &f,
                "h",
                "m",
                "français",
                &[(nodes[1].id.clone(), format!("résumé {i}"))],
                &[concept(&format!("idée{i}"))],
                &[mention(&nodes[0].id, &format!("idée{i}"))],
            )
            .unwrap();
        }
        st
    }

    #[test]
    fn req064_ac1_fresh_base_writes_without_projection_and_matches_general_path() {
        let d1 = tempdir().unwrap();
        let d2 = tempdir().unwrap();
        let mut fresh = with_kept_enrichments(d1.path());
        let mut general = with_kept_enrichments(d2.path());
        let items: Vec<_> = (0..50).map(item_of).collect();
        fresh.reset_with_pending_files(&many_files(50)).unwrap();
        general.reset().unwrap();
        general.insert_pending_files(&many_files(50)).unwrap();
        reset_diagnostics();
        let mut reapplied = 0;
        for it in &items {
            reapplied += fresh
                .replace_structures_counted(std::slice::from_ref(it))
                .unwrap();
        }
        let d = diagnostics();
        assert_eq!(d.total_projections(), 0, "{d:?}");
        assert_eq!(reapplied, 10);
        let mut reapplied_general = 0;
        for it in &items {
            reapplied_general += general
                .replace_structures_counted(std::slice::from_ref(it))
                .unwrap();
        }
        assert_eq!(reapplied_general, 10);
        assert_eq!(graph_dump(&fresh), graph_dump(&general));
    }

    #[test]
    fn req064_ac1_fresh_base_without_shared_nodes_projects_nothing() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.reset_with_pending_files(&many_files(50)).unwrap();
        reset_diagnostics();
        let items: Vec<_> = (0..50).map(item_of).collect();
        st.replace_structures(&items).unwrap();
        assert_eq!(diagnostics().total_projections(), 0);
        assert_eq!(st.count_nodes().unwrap(), 100);
    }

    #[test]
    fn req064_ac2_shared_node_on_fresh_base_follows_the_smallest_path() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let files: Vec<FileRecord> = ["a", "b", "c", "d1.md", "d2.md"]
            .iter()
            .map(|f| file(f))
            .collect();
        st.reset_with_pending_files(&files).unwrap();
        reset_diagnostics();
        let sh = |f: &str, short: &str, sub: SubKind, sum: Option<&str>| {
            Node::new(NodeKind::Type, "p.A", short, Some(f), Some(sub), sum)
        };
        st.replace_structure("c", &[sh("c", "Cc", SubKind::Enum, Some("sc"))], &[])
            .unwrap();
        st.replace_structure("a", &[sh("a", "Aa", SubKind::Class, None)], &[])
            .unwrap();
        st.replace_structure("b", &[sh("b", "Bb", SubKind::Interface, Some("sb"))], &[])
            .unwrap();
        st.replace_structure("d1.md", &[concept("idée")], &[])
            .unwrap();
        st.replace_structure("d2.md", &[concept("idée")], &[])
            .unwrap();
        let n = st.node_by_id("type:p.A").unwrap().unwrap();
        assert_eq!(n.short, "Aa");
        assert_eq!(n.subkind, Some(SubKind::Class));
        assert_eq!(n.file.as_deref(), Some("a"));
        assert_eq!(n.summary.as_deref(), Some("sb"));
        let summary_file: Option<String> = st
            .conn
            .query_row(
                "SELECT summary_file FROM nodes WHERE id = 'type:p.A'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(summary_file.as_deref(), Some("b"));
        let d = diagnostics();
        assert!(d.projections("type:p.A") <= 2, "{d:?}");
        assert!(d.projections("concept:idée") <= 1, "{d:?}");
        assert_eq!(st.node_by_id("concept:idée").unwrap().unwrap().file, None);
    }

    fn assert_no_double_projection(d: &Diagnostics, ids: &[String], max_total: usize) {
        for id in ids {
            assert!(
                d.projections(id) <= 1,
                "{id} projeté {} fois",
                d.projections(id)
            );
        }
        assert!(d.total_projections() as usize <= max_total, "{d:?}");
    }

    #[test]
    fn req064_ac3_general_path_projects_each_touched_node_once() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("x.md")]).unwrap();
        let mk = |range: std::ops::Range<usize>| -> Vec<Node> {
            range
                .map(|i| typed(&format!("p.N{i}"), "x.md", SubKind::Class, Some("a")))
                .collect()
        };
        let old = mk(0..30);
        st.replace_structure("x.md", &old, &[]).unwrap();
        let sums: Vec<(String, String)> = old
            .iter()
            .map(|n| (n.id.clone(), format!("r {}", n.short)))
            .collect();
        st.apply_enrichment("x.md", "h", "m", "français", &sums, &[], &[])
            .unwrap();
        let all: Vec<String> = mk(0..40).into_iter().map(|n| n.id).collect();

        // Réécriture avec enrichissement conservé réappliqué : 30 avant, 30 après, 20 communs.
        reset_diagnostics();
        let n = st
            .replace_structures_counted(&[("x.md".to_string(), mk(10..40), vec![])])
            .unwrap();
        assert_eq!(n, 1);
        assert_no_double_projection(&diagnostics(), &all, 40);
        assert_eq!(st.count_nodes().unwrap(), 30);
        let kept = st.node_by_id("type:p.N15").unwrap().unwrap();
        assert_eq!(kept.summary.as_deref(), Some("r N15"));
        assert!(st.node_by_id("type:p.N5").unwrap().is_none());

        // Enrichissement.
        let new_nodes = mk(10..40);
        let sums: Vec<(String, String)> = new_nodes
            .iter()
            .map(|n| (n.id.clone(), "s".into()))
            .collect();
        reset_diagnostics();
        st.apply_enrichment("x.md", "h", "m", "français", &sums, &[concept("c")], &[])
            .unwrap();
        let mut ids = all.clone();
        ids.push("concept:c".into());
        assert_no_double_projection(&diagnostics(), &ids, 31);

        // Suppression.
        reset_diagnostics();
        assert!(st.remove_file("x.md").unwrap());
        assert_no_double_projection(&diagnostics(), &ids, 31);
        assert_eq!(st.count_nodes().unwrap(), 0);
    }

    // Générateur congruentiel : séquences reproductibles.
    struct Lcg(u64);
    impl Lcg {
        fn below(&mut self, n: usize) -> usize {
            self.0 = self
                .0
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            ((self.0 >> 33) as usize) % n
        }
    }

    #[derive(Debug, Clone)]
    enum Op {
        Write(String, Vec<Node>, Vec<Ref>),
        Enrich(String, String, Vec<(String, String)>, Vec<Node>, Vec<Ref>),
        Remove(String),
        Add(String, String),
        Deps(Vec<Node>),
    }

    fn run_op(st: &mut Store, op: &Op) {
        match op {
            Op::Write(f, n, r) => st.replace_structure(f, n, r).unwrap(),
            Op::Enrich(f, h, s, c, r) => {
                st.apply_enrichment(f, h, "m", "français", s, c, r).unwrap()
            }
            Op::Remove(f) => {
                st.remove_file(f).unwrap();
            }
            Op::Add(f, h) => {
                let mut rec = file(f);
                rec.hash = h.clone();
                st.insert_files(&[rec]).unwrap();
            }
            Op::Deps(d) => st.replace_derived_dependencies(d).unwrap(),
        }
    }

    struct Gen {
        rng: Lcg,
        files: Vec<String>,
        hash: Vec<String>,
        known: Vec<bool>,
        declared: Vec<Vec<Node>>,
    }

    impl Gen {
        fn write(&mut self, i: usize) -> Op {
            let f = self.files[i].clone();
            let mut nodes: Vec<Node> = Vec::new();
            for _ in 0..self.rng.below(5) {
                let k = self.rng.below(6);
                let sub = [SubKind::Class, SubKind::Interface, SubKind::Enum][self.rng.below(3)];
                let sum = (self.rng.below(2) == 0).then(|| format!("p{i}{k}"));
                let n = if self.rng.below(5) == 0 {
                    Node::new(
                        NodeKind::Concept,
                        &format!("c{}", self.rng.below(3)),
                        "c",
                        None,
                        None,
                        sum.as_deref(),
                    )
                } else {
                    let q = format!("p.T{k}");
                    Node::new(
                        NodeKind::Type,
                        &q,
                        &format!("S{i}{k}"),
                        Some(&f),
                        Some(sub),
                        sum.as_deref(),
                    )
                };
                nodes.push(n);
            }
            let ctx = (self.rng.below(2) == 0).then_some(CTX);
            let mut refs = Vec::new();
            if !nodes.is_empty() {
                for _ in 0..self.rng.below(4) {
                    let s = &nodes[self.rng.below(nodes.len())];
                    refs.push(pref(&s.id, &format!("R{}", self.rng.below(4)), ctx));
                }
            }
            self.declared[i] = nodes.clone();
            Op::Write(f, nodes, refs)
        }

        fn enrich(&mut self, i: usize) -> Op {
            let f = self.files[i].clone();
            let decl = self.declared[i].clone();
            let mut sums: Vec<(String, String)> = Vec::new();
            for n in &decl {
                if self.rng.below(2) == 0 && !sums.iter().any(|(id, _)| *id == n.id) {
                    sums.push((n.id.clone(), format!("e{i}")));
                }
            }
            let mut concepts: Vec<Node> = Vec::new();
            for _ in 0..self.rng.below(3) {
                let name = format!("c{}", self.rng.below(4));
                let sum = (self.rng.below(2) == 0).then(|| format!("cs{i}"));
                let c = Node::new(NodeKind::Concept, &name, &name, None, None, sum.as_deref());
                if !concepts.iter().any(|x| x.id == c.id) {
                    concepts.push(c);
                }
            }
            let mut refs = Vec::new();
            if !decl.is_empty() {
                for c in &concepts {
                    if self.rng.below(2) == 0 {
                        refs.push(mention(&decl[self.rng.below(decl.len())].id, &c.qualified));
                    }
                }
                if self.rng.below(3) == 0 {
                    refs.push(mention(&decl[0].id, "inconnu"));
                }
            }
            Op::Enrich(f, self.hash[i].clone(), sums, concepts, refs)
        }

        fn random_op(&mut self) -> Op {
            let i = self.rng.below(self.files.len());
            match self.rng.below(7) {
                0 | 1 if self.known[i] => self.write(i),
                2 | 3 if self.known[i] && !self.declared[i].is_empty() => self.enrich(i),
                4 if self.known[i] => {
                    self.known[i] = false;
                    self.declared[i].clear();
                    Op::Remove(self.files[i].clone())
                }
                5 => {
                    self.known[i] = true;
                    self.hash[i] = ["h", "h2"][self.rng.below(2)].to_string();
                    Op::Add(self.files[i].clone(), self.hash[i].clone())
                }
                _ => Op::Deps(vec![Node::new(
                    NodeKind::Dependency,
                    &format!("g:{}", self.rng.below(3)),
                    "lib",
                    None,
                    None,
                    None,
                )]),
            }
        }
    }

    fn check_random_sequences(seeds: std::ops::Range<u64>) {
        for seed in seeds {
            let nfiles = 4;
            let mut g = Gen {
                rng: Lcg(seed * 7919 + 1),
                files: (0..nfiles).map(|i| format!("f{i}.md")).collect(),
                hash: vec!["h".to_string(); nfiles],
                known: vec![true; nfiles],
                declared: vec![Vec::new(); nfiles],
            };
            let records = |g: &Gen| -> Vec<FileRecord> {
                g.files
                    .iter()
                    .zip(&g.hash)
                    .map(|(f, h)| {
                        let mut r = file(f);
                        r.hash = h.clone();
                        r
                    })
                    .collect()
            };
            // Phase 1 : graphe peuplé avec enrichissements conservés (hash « h »).
            let d1 = tempdir().unwrap();
            let d2 = tempdir().unwrap();
            let mut fresh = Store::open_or_create(d1.path()).unwrap();
            let mut general = Store::open_or_create(d2.path()).unwrap();
            let mut prelude = Vec::new();
            for st in [&mut fresh, &mut general] {
                st.insert_pending_files(&records(&g)).unwrap();
            }
            for i in 0..nfiles {
                prelude.push(g.write(i));
                if !g.declared[i].is_empty() {
                    prelude.push(g.enrich(i));
                }
            }
            for op in &prelude {
                run_op(&mut fresh, op);
                run_op(&mut general, op);
            }
            // Phase 2 : graphe vidé (hash éventuellement changés), puis écritures.
            for i in 0..nfiles {
                g.hash[i] = ["h", "h2"][g.rng.below(2)].to_string();
                g.declared[i].clear();
            }
            fresh.reset_with_pending_files(&records(&g)).unwrap();
            general.reset().unwrap();
            general.insert_pending_files(&records(&g)).unwrap();
            let mut ops = Vec::new();
            for i in 0..nfiles {
                if g.rng.below(5) != 0 {
                    ops.push(g.write(i));
                }
            }
            for _ in 0..g.rng.below(7) {
                ops.push(g.random_op());
            }
            for (k, op) in ops.iter().enumerate() {
                run_op(&mut fresh, op);
                run_op(&mut general, op);
                assert_eq!(
                    graph_dump(&fresh),
                    graph_dump(&general),
                    "graine {seed}, après l'opération {k} : {op:?}"
                );
            }
            // (a) la projection de la 0.20.0 ne change aucune ligne.
            let before = dump(&fresh, "nodes", NODES_COLS);
            project_like_0_20(&fresh);
            assert_eq!(before, dump(&fresh, "nodes", NODES_COLS), "graine {seed}");
            // (b) aucun nœud sans déclaration hors dépendances dérivées.
            let orphans: i64 = fresh
                .conn
                .query_row(
                    "SELECT count(*) FROM nodes WHERE kind <> 'dependency'
                     AND NOT EXISTS (SELECT 1 FROM declarations WHERE node = nodes.id)",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(orphans, 0, "graine {seed}");
        }
    }

    #[test]
    fn req064_ac4_random_sequences_seeds_000_049() {
        check_random_sequences(0..50);
    }

    #[test]
    fn req064_ac4_random_sequences_seeds_050_099() {
        check_random_sequences(50..100);
    }

    #[test]
    fn req064_ac4_random_sequences_seeds_100_149() {
        check_random_sequences(100..150);
    }

    #[test]
    fn req064_ac4_random_sequences_seeds_150_199() {
        check_random_sequences(150..200);
    }

    /// Tables touchées par une suppression de fichiers.
    fn removal_dump(st: &Store) -> Vec<Rows> {
        let mut v = graph_dump(st);
        v.push(dump(st, "files", "path,hash,state"));
        v.push(dump(st, "edges", "source,target,kind"));
        v.push(dump(st, "summary", "id,text"));
        v
    }

    #[test]
    fn req060_remove_files_matches_remove_file_one_by_one() {
        let d1 = tempdir().unwrap();
        let d2 = tempdir().unwrap();
        let mut grouped = with_kept_enrichments(d1.path());
        let mut single = with_kept_enrichments(d2.path());
        let gone = ["d02.md", "d05.md", "d11.md", "d40.md", "unknown.md"];
        reset_diagnostics();
        assert_eq!(grouped.remove_files(&gone).unwrap(), 4);
        assert_eq!(diagnostics().commits(), 1);
        for p in gone {
            single.remove_file(p).unwrap();
        }
        assert_eq!(removal_dump(&grouped), removal_dump(&single));
        assert_eq!(grouped.remove_files(&[]).unwrap(), 0);
        // REQ-257 : `remove_files` garde l'entrée, la purge de fin de commande la retire.
        assert!(grouped.enrichment_entry("d02.md").unwrap().is_some());
        grouped.prune_enrichments().unwrap();
        assert!(grouped.enrichment_entry("d02.md").unwrap().is_none());
    }

    #[test]
    fn req060_ac4_grouped_removal_is_all_or_nothing() {
        let dir = tempdir().unwrap();
        let mut st = with_kept_enrichments(dir.path());
        st.conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_third BEFORE DELETE ON files WHEN old.path = 'd04.md'
                 BEGIN SELECT RAISE(ABORT, 'test'); END;",
            )
            .unwrap();
        let before = removal_dump(&st);
        let err = st
            .remove_files(&["d02.md", "d03.md", "d04.md", "d05.md", "d06.md"])
            .unwrap_err();
        assert!(err.to_string().contains("test"), "{err}");
        assert_eq!(removal_dump(&st), before);
        assert_eq!(st.files().unwrap().len(), 50);
    }

    // --- REQ-226 : appels conservés (schéma 11, DEC-173) ---

    fn enrich_of(tag: &str) -> Enrichment {
        Enrichment {
            served: Vec::new(),
            summaries: vec![("type:p.A".into(), format!("résumé {tag}"))],
            concepts: vec![
                crate::llm::enrich::Concept {
                    name: format!("idée {tag}"),
                    summary: Some("sens".into()),
                    sections: vec!["section:a.md#1".into(), "section:a.md#2".into()],
                },
                crate::llm::enrich::Concept {
                    name: "sans résumé".into(),
                    summary: None,
                    sections: vec![],
                },
            ],
            rejected: vec![format!("écarté {tag}")],
        }
    }

    fn call(path: &str, key: &str, tag: &str) -> CallWrite {
        CallWrite {
            path: path.into(),
            key: key.into(),
            result: enrich_of(tag),
        }
    }

    fn calls_store() -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md"), file("b.md")])
            .unwrap();
        for p in ["a.md", "b.md"] {
            st.replace_structure(p, &[ty(&format!("p.{p}"), p)], &[])
                .unwrap();
        }
        (dir, st)
    }

    fn call_rows(st: &Store) -> Vec<(String, String)> {
        let mut q = st
            .conn
            .prepare("SELECT path, call_key FROM enrich_calls ORDER BY path, call_key")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn whole_item(path: &str, nodes: &[Node]) -> EnrichmentWrite {
        EnrichmentWrite {
            served_model: None,
            call_keys: Vec::new(),
            path: path.into(),
            hash: "h".into(),
            summaries: vec![(nodes[0].id.clone(), "résumé".into())],
            concepts: vec![],
            refs: vec![],
        }
    }

    #[test]
    fn req226_ac1_call_results_round_trip_with_payload_v1() {
        let (_d, mut st) = calls_store();
        let (a, b) = (call("a.md", "k1", "un"), call("a.md", "k2", "deux"));
        st.apply_group("m", "français", &[a.clone(), b.clone()], &[])
            .unwrap();
        let back = st.call_results().unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back["k1"], a.result);
        assert_eq!(back["k2"], b.result);
        let payload: String = st
            .conn
            .query_row(
                "SELECT payload FROM enrich_calls WHERE call_key = 'k1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(payload.contains("\"v\":1"), "{payload}");
    }

    fn parts(requested: &[String]) -> CallKeyParts<'_> {
        CallKeyParts {
            model: "m",
            language: "français",
            prompt_version: 7,
            path: "a.md",
            body: "texte",
            requested,
        }
    }

    #[test]
    fn req226_ac2_key_changes_with_each_element_only() {
        let req = vec!["x".to_string()];
        let base = parts(&req);
        let key = call_key(&base);
        assert_eq!(key, call_key(&parts(&req)));
        assert_eq!(key.len(), 64);
        let other = vec!["z".to_string()];
        let variants = [
            CallKeyParts {
                model: "m2",
                ..base
            },
            CallKeyParts {
                language: "english",
                ..base
            },
            CallKeyParts {
                prompt_version: 8,
                ..base
            },
            CallKeyParts {
                path: "b.md",
                ..base
            },
            CallKeyParts {
                body: "texte2",
                ..base
            },
            CallKeyParts {
                requested: &other,
                ..base
            },
        ];
        let mut keys: Vec<String> = variants.iter().map(call_key).collect();
        keys.push(key);
        let distinct: std::collections::HashSet<_> = keys.iter().collect();
        assert_eq!(distinct.len(), keys.len());
        // Les frontières entre éléments comptent.
        let (r1, r2) = (
            vec!["ab".to_string(), "c".to_string()],
            vec!["a".to_string(), "bc".to_string()],
        );
        assert_ne!(call_key(&parts(&r1)), call_key(&parts(&r2)));
    }

    #[test]
    fn req226_ac3_unreadable_payloads_are_ignored_and_replaced() {
        let (_d, mut st) = calls_store();
        st.apply_group("m", "français", &[call("a.md", "ok", "bon")], &[])
            .unwrap();
        for (k, payload) in [
            ("tronque", "{"),
            (
                "futur",
                r#"{"v":2,"summaries":[],"concepts":[],"rejected":[]}"#,
            ),
            ("autre", r#"{"summaries":5}"#),
        ] {
            st.conn
                .execute(
                    "INSERT INTO enrich_calls(path, call_key, payload) VALUES ('a.md', ?1, ?2)",
                    [k, payload],
                )
                .unwrap();
        }
        let back = st.call_results().unwrap();
        assert_eq!(back.keys().collect::<Vec<_>>(), vec!["ok"]);
        st.apply_group("m", "français", &[call("a.md", "tronque", "neuf")], &[])
            .unwrap();
        let back = st.call_results().unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back["tronque"], enrich_of("neuf"));
    }

    #[test]
    fn req226_ac4_file_write_keeps_its_plan_rows_only_and_rollback_restores() {
        let (_d, mut st) = calls_store();
        let nodes_a = [ty("p.a.md", "a.md")];
        st.apply_group(
            "m",
            "français",
            &[
                call("a.md", "k1", "1"),
                call("a.md", "k2", "2"),
                call("a.md", "k3", "3"),
                call("b.md", "k9", "9"),
            ],
            &[],
        )
        .unwrap();
        let plan = |keys: &[&str]| EnrichmentWrite {
            call_keys: keys.iter().map(|k| k.to_string()).collect(),
            ..whole_item("a.md", &nodes_a)
        };
        // Groupe annulé par un fichier inconnu : lignes et nouveaux résultats comme avant.
        let unknown = EnrichmentWrite {
            path: "inconnu.md".into(),
            ..plan(&["k1"])
        };
        let before = call_rows(&st);
        assert!(st
            .apply_group(
                "m",
                "français",
                &[call("a.md", "k4", "4")],
                &[plan(&["k1", "k2", "k4"]), unknown],
            )
            .is_err());
        assert_eq!(call_rows(&st), before);
        // Plan k1, k2, k4 et réponse de k4 : exactement ces lignes, celles de b.md inchangées.
        st.apply_group(
            "m",
            "français",
            &[call("a.md", "k4", "4")],
            &[plan(&["k1", "k2", "k4"])],
        )
        .unwrap();
        let rows = |p: &str, ks: &[&str]| -> Vec<(String, String)> {
            ks.iter().map(|k| (p.to_string(), k.to_string())).collect()
        };
        let mut expected = rows("a.md", &["k1", "k2", "k4"]);
        expected.extend(rows("b.md", &["k9"]));
        assert_eq!(call_rows(&st), expected);
        // Même plan réécrit : inchangé (annulation du suivant sans effet sur les lignes).
        st.apply_enrichments("m", "français", &[plan(&["k1", "k2", "k4"])])
            .unwrap();
        assert_eq!(call_rows(&st), expected);
        // Fichier d'un seul appel (aucune clé de plan) : aucune ligne pour lui.
        st.apply_enrichments("m", "français", &[plan(&[])]).unwrap();
        assert_eq!(call_rows(&st), rows("b.md", &["k9"]));
        // apply_enrichment (un fichier) n'a aucun plan : aucune ligne.
        st.apply_enrichment("b.md", "h", "m", "français", &[], &[], &[])
            .unwrap();
        assert!(call_rows(&st).is_empty());
    }

    #[test]
    fn req226_ac5_calls_without_file_commit_once_and_keep_the_resolution_marker() {
        let (_d, mut st) = calls_store();
        set_resolution_tx(&st.conn, RESOLUTION_DONE).unwrap();
        st.stale = false;
        reset_diagnostics();
        st.apply_group("m", "français", &[], &[]).unwrap();
        assert_eq!(diagnostics().commits(), 0);
        st.apply_group("m", "français", &[call("a.md", "k1", "1")], &[])
            .unwrap();
        assert_eq!(diagnostics().commits(), 1);
        assert_eq!(marker(&st).as_deref(), Some(RESOLUTION_DONE));
        assert!(!st.stale);
        // Avec un fichier complet, le marqueur passe à `à résoudre`.
        let nodes_a = [ty("p.a.md", "a.md")];
        st.apply_group(
            "m",
            "français",
            &[call("b.md", "k2", "2")],
            &[whole_item("a.md", &nodes_a)],
        )
        .unwrap();
        assert_eq!(marker(&st).as_deref(), Some(RESOLUTION_PENDING));
        assert_eq!(call_rows(&st), vec![("b.md".to_string(), "k2".to_string())]);
    }

    #[test]
    fn req226_ac6_prune_removes_rows_of_missing_paths_without_counting_them() {
        let (_d, mut st) = calls_store();
        st.apply_group(
            "m",
            "français",
            &[call("a.md", "k1", "1"), call("gone.md", "k2", "2")],
            &[],
        )
        .unwrap();
        // gone.md n'est pas dans `files` ; a.md y est, avec une autre empreinte que celle d'un
        // enrichissement éventuel : ses lignes restent.
        st.conn
            .execute("UPDATE files SET hash = 'autre' WHERE path = 'a.md'", [])
            .unwrap();
        assert_eq!(st.prune_enrichments().unwrap(), 0);
        assert_eq!(call_rows(&st), vec![("a.md".to_string(), "k1".to_string())]);
        // La valeur rendue ne compte que `enrichments`.
        st.apply_enrichment("b.md", "h", "m", "français", &[], &[], &[])
            .unwrap();
        st.apply_group("m", "français", &[call("gone.md", "k3", "3")], &[])
            .unwrap();
        st.conn
            .execute("UPDATE files SET hash = 'autre' WHERE path = 'b.md'", [])
            .unwrap();
        assert_eq!(st.prune_enrichments().unwrap(), 0);
        assert_eq!(call_rows(&st), vec![("a.md".to_string(), "k1".to_string())]);
    }

    #[test]
    fn req258_schema_sql_and_constant_declare_the_same_table() {
        assert!(SCHEMA.contains(ENRICHMENTS_DDL));
    }

    #[test]
    fn req226_schema_sql_and_constant_declare_the_same_table() {
        assert!(SCHEMA.contains(ENRICH_CALLS_DDL));
        let (_d, st) = calls_store();
        let sql: String = st
            .conn
            .query_row(
                "SELECT sql FROM sqlite_master WHERE name = 'enrich_calls'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(format!("{sql};"), ENRICH_CALLS_DDL);
    }

    #[test]
    fn req226_migration_10_to_11_creates_the_table_and_a_conflict_cancels_it() {
        let dir = tempdir().unwrap();
        drop(Store::open_or_create(dir.path()).unwrap());
        downgrade_to_10(dir.path());
        let st = Store::open_readonly(dir.path()).unwrap();
        assert_eq!(st.opened_schema_version(), 10);
        drop(st);
        let st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(st.schema_version().unwrap(), 17);
        assert!(st.call_results().unwrap().is_empty());
        drop(st);
        downgrade_to_10(dir.path());
        Connection::open(db_path(dir.path()))
            .unwrap()
            .execute_batch("CREATE TABLE enrich_calls(x)")
            .unwrap();
        assert!(Store::open_or_create(dir.path()).is_err());
        assert_eq!(st_user_version(dir.path()), 10);
    }

    #[test]
    fn req060_apply_enrichments_matches_one_by_one_in_one_commit() {
        let d1 = tempdir().unwrap();
        let d2 = tempdir().unwrap();
        let mk = |repo: &Path| {
            let mut st = Store::open_or_create(repo).unwrap();
            st.insert_pending_files(&many_files(6)).unwrap();
            let items: Vec<_> = (0..6).map(item_of).collect();
            st.replace_structures(&items).unwrap();
            st
        };
        let writes: Vec<EnrichmentWrite> = (0..4)
            .map(|i| {
                let (f, nodes, _) = item_of(i);
                EnrichmentWrite {
                    served_model: None,
                    call_keys: Vec::new(),
                    path: f,
                    hash: "h".into(),
                    summaries: vec![(nodes[1].id.clone(), format!("résumé {i}"))],
                    concepts: vec![concept(&format!("idée{i}"))],
                    refs: vec![mention(&nodes[0].id, &format!("idée{i}"))],
                }
            })
            .collect();
        let mut grouped = mk(d1.path());
        let mut single = mk(d2.path());
        reset_diagnostics();
        grouped.apply_enrichments("m", "français", &writes).unwrap();
        assert_eq!(diagnostics().commits(), 1);
        for w in &writes {
            single
                .apply_enrichment(
                    &w.path,
                    &w.hash,
                    "m",
                    "français",
                    &w.summaries,
                    &w.concepts,
                    &w.refs,
                )
                .unwrap();
        }
        assert_eq!(graph_dump(&grouped), graph_dump(&single));
        // Un fichier inconnu annule tout le groupe.
        let mut bad = writes.clone();
        bad.push(EnrichmentWrite {
            served_model: None,
            call_keys: Vec::new(),
            path: "inconnu.md".into(),
            hash: "h".into(),
            summaries: vec![],
            concepts: vec![],
            refs: vec![],
        });
        let before = graph_dump(&grouped);
        let (f, nodes, _) = item_of(5);
        bad[0] = EnrichmentWrite {
            served_model: None,
            call_keys: Vec::new(),
            path: f,
            hash: "h2".into(),
            summaries: vec![(nodes[0].id.clone(), "autre".into())],
            concepts: vec![],
            refs: vec![],
        };
        assert!(grouped.apply_enrichments("m", "français", &bad).is_err());
        assert_eq!(graph_dump(&grouped), before);
    }

    // --- REQ-069 : schéma 8, clé, tête et statut des références, marqueur ---

    fn marker(st: &Store) -> Option<String> {
        st.conn
            .query_row("SELECT value FROM meta WHERE key = 'resolution'", [], |r| {
                r.get(0)
            })
            .ok()
    }

    fn strings(st: &Store, sql: &str) -> Vec<String> {
        let mut q = st.conn.prepare(sql).unwrap();
        q.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn req069_ac1_fresh_graph_has_key_head_and_status_columns_and_indexes() {
        let dir = tempdir().unwrap();
        let st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(
            strings(
                &st,
                "SELECT name FROM pragma_table_info('refs') ORDER BY cid"
            ),
            [
                "id",
                "source",
                "file",
                "kind",
                "target_name",
                "origin",
                "target_key",
                "target_head",
                "unresolved"
            ]
        );
        for (name, cols, sql) in [
            (
                "idx_refs_key",
                "target_key",
                "CREATE INDEX idx_refs_key ON refs(target_key)",
            ),
            (
                "idx_refs_head",
                "target_head",
                "CREATE INDEX idx_refs_head ON refs(target_head) WHERE target_head IS NOT NULL",
            ),
            (
                "idx_refs_unresolved",
                "unresolved",
                "CREATE INDEX idx_refs_unresolved ON refs(unresolved) WHERE unresolved = 1",
            ),
        ] {
            assert_eq!(
                strings(
                    &st,
                    &format!("SELECT name FROM pragma_index_info('{name}') ORDER BY seqno")
                ),
                [cols],
                "{name}"
            );
            assert_eq!(
                strings(
                    &st,
                    &format!("SELECT sql FROM sqlite_master WHERE name = '{name}'")
                ),
                [sql]
            );
        }
        assert_eq!(st_user_version(dir.path()), SCHEMA_VERSION);
        assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION);
        assert_eq!(
            strings(&st, "SELECT value FROM meta WHERE key = 'schema_version'"),
            [SCHEMA_VERSION.to_string()]
        );
    }

    const KEY_NAMES: [&str; 8] = [
        "a.b.C", "C", " C ", "T.m", "x/y#z", "g:a:1.0", "a.b/c.d", "",
    ];
    const KEYS: [&str; 8] = ["C", "C", "C", "m", "z", "0", "d", ""];
    const HEADS: [Option<&str>; 8] = [
        Some("a"),
        None,
        None,
        Some("T"),
        None,
        Some("g:a:1"),
        Some("a"),
        None,
    ];

    fn key_rows(st: &Store, origin: &str) -> Vec<(String, String, Option<String>)> {
        let mut q = st
            .conn
            .prepare("SELECT target_name, target_key, target_head FROM refs WHERE origin = ?1 ORDER BY id")
            .unwrap();
        q.query_map([origin], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn expected_keys() -> Vec<(String, String, Option<String>)> {
        (0..8)
            .map(|i| {
                (
                    KEY_NAMES[i].to_string(),
                    KEYS[i].to_string(),
                    HEADS[i].map(String::from),
                )
            })
            .collect()
    }

    #[test]
    fn req069_ac2_key_and_head_are_written_by_every_reference_path() {
        let refs_of = |src: &str| -> Vec<Ref> {
            KEY_NAMES
                .iter()
                .map(|n| Ref {
                    source: src.into(),
                    kind: EdgeKind::Imports,
                    target_name: (*n).into(),
                    context: None,
                })
                .collect()
        };
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let a = ty("p.A", "a.java");
        // Base fraîche.
        st.reset_with_pending_files(&[file("a.java")]).unwrap();
        st.replace_structure("a.java", std::slice::from_ref(&a), &refs_of(&a.id))
            .unwrap();
        assert_eq!(key_rows(&st, "parse"), expected_keys());
        // Chemin général : le même fichier réécrit.
        st.replace_structure("a.java", std::slice::from_ref(&a), &refs_of(&a.id))
            .unwrap();
        assert_eq!(key_rows(&st, "parse"), expected_keys());
        // Enrichissement.
        st.apply_enrichment("a.java", "h", "m", "français", &[], &[], &refs_of(&a.id))
            .unwrap();
        assert_eq!(key_rows(&st, "llm"), expected_keys());
        let flagged: i64 = st
            .conn
            .query_row("SELECT count(*) FROM refs WHERE unresolved <> 0", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(flagged, 0);
    }

    fn marked(st: &Store) -> Vec<(String, String, String)> {
        let mut q = st
            .conn
            .prepare("SELECT source, kind, target_name FROM refs WHERE unresolved = 1 ORDER BY source, kind, target_name")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn expected_unresolved(st: &Store) -> Vec<(String, String, String)> {
        let mut v: Vec<_> = crate::resolve::unresolved(st)
            .unwrap()
            .into_iter()
            .map(|r| (r.source, r.kind.as_str().to_string(), r.target_name))
            .collect();
        v.sort();
        v
    }

    #[test]
    fn req069_ac3_status_and_marker_follow_the_full_pass() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        st.insert_pending_files(&[file("a.java"), file("b.md")])
            .unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        let (a, b) = (ty("p.A", "a.java"), ty("p.B", "a.java"));
        let doc = Node::new(NodeKind::Document, "b.md", "b.md", Some("b.md"), None, None);
        st.replace_structures(&[
            (
                "a.java".to_string(),
                vec![a.clone(), b.clone()],
                vec![
                    pref(&a.id, "p.B", None),
                    pref(&a.id, "Absent", None),
                    pref(&b.id, "Autre", None),
                    mention(&a.id, "texte libre"),
                ],
            ),
            ("b.md".to_string(), vec![doc.clone()], vec![]),
        ])
        .unwrap();
        st.apply_enrichment(
            "b.md",
            "h",
            "m",
            "français",
            &[],
            &[concept("idée")],
            &[mention(&doc.id, "Inconnue"), mention(&doc.id, "idée")],
        )
        .unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        let stats = crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        let expected = expected_unresolved(&st);
        assert!(expected.len() >= 3, "{expected:?}");
        assert_eq!(stats.unresolved, expected.len());
        assert_eq!(marked(&st), expected);
        // Une deuxième passe complète remet à zéro avant de marquer (journal absent : la passe
        // n'est pas incrémentale, le statut a été modifié hors du stockage).
        st.log = None;
        st.conn
            .execute(
                "UPDATE refs SET unresolved = 1 WHERE target_name = 'p.B'",
                [],
            )
            .unwrap();
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(marked(&st), expected);

        // Écritures qui remettent le marqueur à « à résoudre » ; passe qui le remet à « à jour ».
        st.insert_files(&[file("c.md")]).unwrap();
        st.set_enrich_model("m").unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        st.replace_structure("c.md", &[ty("p.C", "c.md")], &[])
            .unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        crate::resolve::resolve(&mut st).unwrap();
        st.apply_enrichments(
            "m",
            "français",
            &[EnrichmentWrite {
                served_model: None,
                call_keys: Vec::new(),
                path: "b.md".into(),
                hash: "h".into(),
                summaries: vec![],
                concepts: vec![],
                refs: vec![],
            }],
        )
        .unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        st.remove_files(&["c.md"]).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(marked(&st), expected_unresolved(&st));
        st.reset_with_pending_files(&[file("a.java")]).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        st.reset().unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
    }

    /// AC-066-4 : les requêtes de la passe incrémentale passent par des index ; seules exceptions,
    /// nommées : le chargement des nœuds de l'index de résolution et le compte des liens.
    #[test]
    fn req066_ac4_incremental_queries_use_indexes() {
        let dir = tempdir().unwrap();
        let st = Store::open_or_create(dir.path()).unwrap();
        let scans_nodes = ["RESOLVE_NODES"];
        let scans_edges = ["COUNT_EDGES", "SUMMARY_TOP_DEGREES"];
        for (name, sql) in INCREMENTAL_QUERIES {
            let mut stmt = st
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let params = vec![rusqlite::types::Value::Null; stmt.parameter_count()];
            let details: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(params), |r| r.get(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            assert!(!details.is_empty() || name.starts_with("INSERT"), "{name}");
            let joined = details.join(" | ");
            assert_eq!(
                joined.contains("SCAN nodes"),
                scans_nodes.contains(&name),
                "{name} : {joined}"
            );
            assert_eq!(
                joined.contains("SCAN edges"),
                scans_edges.contains(&name),
                "{name} : {joined}"
            );
            assert!(!joined.contains("SCAN refs"), "{name} : {joined}");
            assert!(!joined.contains("SCAN declarations"), "{name} : {joined}");
        }
    }

    /// AC-062-2 : `edges_at` et `refresh_nodes` passent par des index.
    #[test]
    fn req062_ac2_edges_and_projection_use_indexes() {
        let dir = tempdir().unwrap();
        let st = Store::open_or_create(dir.path()).unwrap();
        let plan = |sql: &str| -> Vec<String> {
            let mut stmt = st
                .conn
                .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
                .unwrap();
            let params = vec![rusqlite::types::Value::Null; stmt.parameter_count()];
            let rows: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(params), |r| r.get(3))
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            let joined = rows.join(" | ");
            assert!(!joined.contains("SCAN edges"), "{joined}");
            assert!(!joined.contains("SCAN declarations"), "{joined}");
            rows
        };
        let out = plan(EDGES_OUT);
        assert!(
            out.iter().any(|l| l.contains("sqlite_autoindex_edges_1")),
            "{out:?}"
        );
        let inc = plan(EDGES_IN);
        assert!(
            inc.iter().any(|l| l.contains("idx_edges_target")),
            "{inc:?}"
        );
        let refresh = plan(REFRESH_NODE);
        let searches: Vec<&String> = refresh
            .iter()
            .filter(|l| l.contains("SEARCH declarations"))
            .collect();
        assert_eq!(searches.len(), 6, "{refresh:?}");
        assert!(
            searches
                .iter()
                .all(|l| l.contains("idx_declarations_node_file")),
            "{refresh:?}"
        );
        assert!(
            !refresh
                .iter()
                .any(|l| l.contains("USE TEMP B-TREE FOR ORDER BY")),
            "{refresh:?}"
        );
    }

    /// AC-069-3, passe incrémentale : le statut stocké et le marqueur suivent la passe.
    #[test]
    fn req069_ac3_status_and_marker_follow_the_incremental_pass() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.java"), file("b.md"), file("c.java")])
            .unwrap();
        let (a, b) = (ty("p.A", "a.java"), ty("p.B", "a.java"));
        let doc = Node::new(NodeKind::Document, "b.md", "b.md", Some("b.md"), None, None);
        st.replace_structures(&[
            (
                "a.java".to_string(),
                vec![a.clone(), b.clone()],
                vec![
                    pref(&a.id, "p.B", None),
                    pref(&a.id, "Absent", None),
                    pref(&b.id, "Later", None),
                    mention(&a.id, "texte libre"),
                ],
            ),
            (
                "b.md".to_string(),
                vec![doc.clone()],
                vec![mention(&doc.id, "Inconnue")],
            ),
        ])
        .unwrap();
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        assert_eq!(marked(&st).len(), 2);
        reset_diagnostics();

        // `Later` apparaît : sa référence se résout ; une nouvelle référence reste non résolue.
        let later = ty("q.Later", "c.java");
        st.replace_structure(
            "c.java",
            std::slice::from_ref(&later),
            &[pref(&later.id, "Nulle part", None)],
        )
        .unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        let stats = crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(diagnostics().incremental_passes(), 1);
        assert_eq!(diagnostics().full_passes(), 0);
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        let expected = expected_unresolved(&st);
        assert_eq!(expected.len(), 2, "{expected:?}");
        assert_eq!(stats.unresolved, expected.len());
        assert_eq!(marked(&st), expected);
        assert_eq!(st.count_unresolved().unwrap(), expected.len());

        // `Later` disparaît : sa référence redevient non résolue.
        st.remove_files(&["c.java"]).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(diagnostics().incremental_passes(), 2);
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        let expected = expected_unresolved(&st);
        assert_eq!(expected.len(), 2, "{expected:?}");
        assert_eq!(marked(&st), expected);

        // Écritures qui ne touchent ni nœuds ni références : le marqueur reste `à jour`.
        st.insert_files(&[file("d.md")]).unwrap();
        st.set_enrich_model("m").unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        st.apply_enrichments(
            "m",
            "français",
            &[EnrichmentWrite {
                served_model: None,
                call_keys: Vec::new(),
                path: "b.md".into(),
                hash: "h".into(),
                summaries: vec![],
                concepts: vec![concept("idée")],
                refs: vec![mention(&doc.id, "idée"), mention(&doc.id, "Inconnue2")],
            }],
        )
        .unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(diagnostics().incremental_passes(), 3);
        let expected = expected_unresolved(&st);
        assert_eq!(expected.len(), 4, "{expected:?}");
        assert_eq!(marked(&st), expected);
        assert_eq!(st.count_unresolved().unwrap(), expected.len());
    }

    #[test]
    fn req069_marker_is_written_once_by_the_first_write_and_rolls_back_with_it() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        // Écriture refusée : le marqueur reste « à jour ».
        let a = ty("p.A", "a.md");
        let bad = Ref {
            kind: EdgeKind::Contains,
            ..pref(&a.id, "x", None)
        };
        assert!(st
            .replace_structure("a.md", std::slice::from_ref(&a), &[bad])
            .is_err());
        assert_eq!(marker(&st).as_deref(), Some("à jour"));
        st.replace_structure("a.md", &[a], &[]).unwrap();
        assert_eq!(marker(&st).as_deref(), Some("à résoudre"));
    }

    #[test]
    fn req069_ac4_schemas_7_6_and_5_are_migrated_with_key_head_and_marker() {
        let fresh_dir = tempdir().unwrap();
        let fresh_keys = {
            let st = rich(fresh_dir.path());
            dump(&st, "refs", "id,target_key,target_head,unresolved")
        };
        assert!(!fresh_keys.is_empty());
        let fresh_status = {
            let mut st = Store::open_existing(fresh_dir.path()).unwrap();
            crate::resolve::resolve(&mut st).unwrap();
            dump(&st, "refs", "id,unresolved")
        };
        for version in [8, 7, 6, 5] {
            for existing in [false, true] {
                let (dir, mut st, before) = migrated_from(version, existing);
                let ctx = format!("depuis {version}, existing={existing}");
                assert_eq!(st.schema_version().unwrap(), SCHEMA_VERSION, "{ctx}");
                assert_eq!(st_user_version(dir.path()), SCHEMA_VERSION, "{ctx}");
                assert_eq!(snapshot7(&st), before, "{ctx}");
                assert_eq!(
                    dump(&st, "refs", "id,target_key,target_head,unresolved"),
                    fresh_keys,
                    "{ctx}"
                );
                assert_eq!(marker(&st).as_deref(), Some("à résoudre"), "{ctx}");
                crate::resolve::resolve(&mut st).unwrap();
                assert_eq!(dump(&st, "refs", "id,unresolved"), fresh_status, "{ctx}");
                assert_eq!(marker(&st).as_deref(), Some("à jour"), "{ctx}");
            }
        }
    }

    #[test]
    fn req069_ac4_migrated_keys_match_the_function() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let a = ty("p.A", "a.java");
        st.insert_pending_files(&[file("a.java")]).unwrap();
        let refs: Vec<Ref> = KEY_NAMES.iter().map(|n| pref(&a.id, n, None)).collect();
        st.replace_structure("a.java", &[a], &refs).unwrap();
        drop(st);
        downgrade_to_7(dir.path());
        let st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(key_rows(&st, "parse"), expected_keys());
    }

    #[test]
    fn req066_ac7_a_contains_reference_is_refused_and_leaves_the_graph_unchanged() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.java"), file("b.java")])
            .unwrap();
        let (a, b) = (ty("p.A", "a.java"), ty("p.B", "b.java"));
        st.replace_structure(
            "b.java",
            std::slice::from_ref(&b),
            &[pref(&b.id, "A", Some(CTX))],
        )
        .unwrap();
        let contains = |src: &str| Ref {
            kind: EdgeKind::Contains,
            ..pref(src, "x", None)
        };
        let all = |st: &Store| {
            let mut v = graph_dump(st);
            v.push(dump(st, "edges", "source,target,kind"));
            v.push(dump(st, "meta", "key,value"));
            v
        };
        // Chemin général : le fichier b.java existe déjà.
        let before = all(&st);
        let e = st
            .replace_structure(
                "b.java",
                std::slice::from_ref(&b),
                &[pref(&b.id, "A", Some(CTX)), contains(&b.id)],
            )
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("référence de genre contains refusée dans b.java"),
            "{e}"
        );
        assert_eq!(all(&st), before);
        // Plusieurs fichiers en une transaction : rien n'est écrit pour a.java non plus.
        assert!(st
            .replace_structures(&[
                ("a.java".to_string(), vec![a.clone()], vec![]),
                ("b.java".to_string(), vec![b.clone()], vec![contains(&b.id)]),
            ])
            .is_err());
        assert_eq!(all(&st), before);
        // Base fraîche.
        st.reset_with_pending_files(&[file("a.java")]).unwrap();
        let fresh = all(&st);
        assert!(st
            .replace_structure("a.java", std::slice::from_ref(&a), &[contains(&a.id)])
            .is_err());
        assert_eq!(all(&st), fresh);
        // Enrichissement.
        st.replace_structure("a.java", std::slice::from_ref(&a), &[])
            .unwrap();
        let before = all(&st);
        let e = st
            .apply_enrichment("a.java", "h", "m", "français", &[], &[], &[contains(&a.id)])
            .unwrap_err();
        assert!(
            e.to_string()
                .contains("référence de genre contains refusée dans a.java"),
            "{e}"
        );
        assert_eq!(all(&st), before);
        assert!(st
            .apply_enrichments(
                "m",
                "français",
                &[EnrichmentWrite {
                    served_model: None,
                    call_keys: Vec::new(),
                    path: "a.java".into(),
                    hash: "h".into(),
                    summaries: vec![],
                    concepts: vec![],
                    refs: vec![contains(&a.id)],
                }],
            )
            .is_err());
        assert_eq!(all(&st), before);
    }

    // --- REQ-066 : journal des changements et compteurs de lecture (DEC-077 point 1) ---

    type Ids = std::collections::BTreeSet<String>;

    fn ids(v: &[&str]) -> Ids {
        v.iter().map(|s| s.to_string()).collect()
    }

    fn log_of(st: &Store) -> ChangeLog {
        st.change_log().expect("journal tenu").clone()
    }

    fn expected(
        inserted: &[&str],
        deleted: &[&str],
        changed: &[&str],
        files: &[&str],
        sources: &[&str],
    ) -> ChangeLog {
        ChangeLog {
            inserted: ids(inserted),
            deleted: ids(deleted),
            declarations_changed: ids(changed),
            files: ids(files),
            removed_sources: ids(sources),
        }
    }

    fn settle(st: &mut Store) {
        crate::resolve::resolve(st).unwrap();
        assert_eq!(log_of(st), ChangeLog::default());
    }

    fn jref(src: &Node, target: &str) -> Ref {
        pref(&src.id, target, Some(CTX))
    }

    /// a.java : A, B, S (partagé) ; c.java : S, C. Graphe résolu, journal vide.
    fn shared_graph(repo: &Path) -> Store {
        let mut st = Store::open_or_create(repo).unwrap();
        st.insert_pending_files(&[file("a.java"), file("c.java")])
            .unwrap();
        let (a, b, s) = (
            ty("p.A", "a.java"),
            ty("p.B", "a.java"),
            ty("p.S", "a.java"),
        );
        let (s2, c) = (ty("p.S", "c.java"), ty("p.C", "c.java"));
        st.replace_structure(
            "a.java",
            &[a.clone(), b.clone(), s],
            &[jref(&a, "p.C"), jref(&b, "p.S")],
        )
        .unwrap();
        st.replace_structure("c.java", &[s2, c.clone()], &[jref(&c, "p.A")])
            .unwrap();
        settle(&mut st);
        st
    }

    #[test]
    fn req066_journal_is_none_or_empty_according_to_the_marker() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        assert!(st.change_log().is_none());
        st.insert_pending_files(&[file("a.java")]).unwrap();
        st.reset_with_pending_files(&[file("a.java")]).unwrap();
        assert!(st.change_log().is_none());
        // Base fraîche : le journal n'est pas tenu.
        let a = ty("p.A", "a.java");
        st.replace_structure("a.java", std::slice::from_ref(&a), &[jref(&a, "x")])
            .unwrap();
        assert!(st.change_log().is_none());
        drop(st);
        // Graphe `à résoudre` à l'ouverture.
        let mut st = Store::open_existing(dir.path()).unwrap();
        assert!(st.change_log().is_none());
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(log_of(&st), ChangeLog::default());
        st.replace_structure("a.java", std::slice::from_ref(&a), &[])
            .unwrap();
        assert!(!log_of(&st).is_empty());
        drop(st);
        // Écriture sans passe : le marqueur est `à résoudre`.
        let mut st = Store::open_existing(dir.path()).unwrap();
        assert!(st.change_log().is_none());
        crate::resolve::resolve(&mut st).unwrap();
        drop(st);
        // Graphe `à jour` à l'ouverture : journal vide.
        let mut st = Store::open_existing(dir.path()).unwrap();
        assert_eq!(st.change_log(), Some(&ChangeLog::default()));
        st.reset().unwrap();
        assert!(st.change_log().is_none());
        // Un graphe créé est `à résoudre`.
        let other = tempdir().unwrap();
        let st = Store::open_or_create(other.path()).unwrap();
        assert!(st.change_log().is_none());
    }

    #[test]
    fn req066_journal_of_a_new_file() {
        let dir = tempdir().unwrap();
        let mut st = shared_graph(dir.path());
        st.insert_pending_files(&[file("d.java")]).unwrap();
        assert_eq!(log_of(&st), ChangeLog::default());
        let d = ty("p.D", "d.java");
        st.replace_structure("d.java", std::slice::from_ref(&d), &[jref(&d, "p.A")])
            .unwrap();
        assert_eq!(
            log_of(&st),
            expected(&["type:p.D"], &[], &["type:p.D"], &["d.java"], &[])
        );
        // Sans référence, le fichier n'est pas dans le journal.
        st.insert_pending_files(&[file("e.java")]).unwrap();
        st.replace_structure("e.java", &[ty("p.E", "e.java")], &[])
            .unwrap();
        let log = log_of(&st);
        assert!(log.inserted.contains("type:p.E"));
        assert!(!log.files.contains("e.java"));
    }

    #[test]
    fn req066_journal_of_a_modified_file() {
        let dir = tempdir().unwrap();
        let mut st = shared_graph(dir.path());
        let (a, s) = (ty("p.A", "a.java"), ty("p.S", "a.java"));
        let d = ty("p.D", "a.java");
        // B retiré, D ajouté, A et S redéclarés à l'identique, références réécrites.
        st.replace_structure(
            "a.java",
            &[a.clone(), s, d],
            &[jref(&a, "p.C"), jref(&a, "p.D")],
        )
        .unwrap();
        assert_eq!(
            log_of(&st),
            expected(
                &["type:p.D"],
                &["type:p.B"],
                &["type:p.B", "type:p.D"],
                &["a.java"],
                &["type:p.A", "type:p.B"]
            )
        );
    }

    #[test]
    fn req066_journal_shared_node_kept_but_declarations_changed() {
        let dir = tempdir().unwrap();
        let mut st = shared_graph(dir.path());
        let (a, b) = (ty("p.A", "a.java"), ty("p.B", "a.java"));
        st.replace_structure("a.java", &[a.clone(), b.clone()], &[jref(&a, "p.C")])
            .unwrap();
        // S n'est plus déclaré par a.java mais l'est encore par c.java : conservé.
        assert_eq!(
            log_of(&st),
            expected(
                &[],
                &[],
                &["type:p.S"],
                &["a.java"],
                &["type:p.A", "type:p.B"]
            )
        );
        assert!(st.node_by_id("type:p.S").unwrap().is_some());
    }

    #[test]
    fn req066_journal_ignores_a_summary_only_change() {
        let dir = tempdir().unwrap();
        let mut st = shared_graph(dir.path());
        st.apply_enrichment(
            "a.java",
            "h",
            "m",
            "français",
            &[("type:p.A".into(), "résumé".into())],
            &[],
            &[],
        )
        .unwrap();
        assert!(log_of(&st).is_empty(), "{:?}", log_of(&st));
        // Même chose en réécrivant la structure : seules les références y figurent.
        let (a, b, s) = (
            ty("p.A", "a.java"),
            ty("p.B", "a.java"),
            ty("p.S", "a.java"),
        );
        st.replace_structure("a.java", &[a.clone(), b.clone(), s], &[jref(&a, "p.C")])
            .unwrap();
        let log = log_of(&st);
        assert!(log.declarations_changed.is_empty() && log.inserted.is_empty());
        assert!(log.deleted.is_empty());
    }

    #[test]
    fn req066_journal_of_enrichments() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        let d = ty("p.D", "a.md");
        st.replace_structure("a.md", std::slice::from_ref(&d), &[])
            .unwrap();
        settle(&mut st);
        let write = |st: &mut Store, concepts: &[&str], refs: &[(&str, &str)]| {
            st.apply_enrichments(
                "m",
                "français",
                &[EnrichmentWrite {
                    served_model: None,
                    call_keys: Vec::new(),
                    path: "a.md".into(),
                    hash: "h".into(),
                    summaries: vec![],
                    concepts: concepts.iter().map(|c| concept(c)).collect(),
                    refs: refs.iter().map(|(s, t)| mention(s, t)).collect(),
                }],
            )
            .unwrap();
        };
        // Concept ajouté.
        write(&mut st, &["c1"], &[("type:p.D", "c1")]);
        assert_eq!(
            log_of(&st),
            expected(&["concept:c1"], &[], &["concept:c1"], &["a.md"], &[])
        );
        settle(&mut st);
        // Concept remplacé : c1 retiré, c2 ajouté, références `llm` remplacées.
        write(&mut st, &["c2"], &[("type:p.D", "c2")]);
        assert_eq!(
            log_of(&st),
            expected(
                &["concept:c2"],
                &["concept:c1"],
                &["concept:c1", "concept:c2"],
                &["a.md"],
                &["type:p.D"]
            )
        );
        settle(&mut st);
        // Concept conservé, référence `llm` remplacée seule.
        write(
            &mut st,
            &["c2"],
            &[("type:p.D", "c2"), ("type:p.D", "c2 bis")],
        );
        assert_eq!(
            log_of(&st),
            expected(&[], &[], &[], &["a.md"], &["type:p.D"])
        );
        settle(&mut st);
        // Concept retiré, plus aucune référence.
        write(&mut st, &[], &[]);
        assert_eq!(
            log_of(&st),
            expected(
                &[],
                &["concept:c2"],
                &["concept:c2"],
                &["a.md"],
                &["type:p.D"]
            )
        );
        // Un enregistrement vide ne change rien.
        settle(&mut st);
        write(&mut st, &[], &[]);
        assert!(log_of(&st).is_empty());
    }

    /// AC-088-3 : `needs_resolution()` suit le marqueur `meta.resolution`.
    #[test]
    fn req088_ac3_needs_resolution_follows_the_marker() {
        let dir = tempdir().unwrap();
        let mut st = shared_graph(dir.path());
        assert!(!st.needs_resolution().unwrap(), "après une passe");
        st.insert_pending_files(&[file("d.java")]).unwrap();
        st.replace_structure("d.java", &[ty("p.D", "d.java")], &[])
            .unwrap();
        assert!(st.needs_resolution().unwrap(), "après replace_structure");
        settle(&mut st);
        assert!(!st.needs_resolution().unwrap());
        st.apply_enrichments(
            "m",
            "français",
            &[EnrichmentWrite {
                served_model: None,
                call_keys: Vec::new(),
                path: "a.java".into(),
                hash: "h".into(),
                summaries: vec![],
                concepts: vec![concept("idée")],
                refs: vec![],
            }],
        )
        .unwrap();
        assert!(st.needs_resolution().unwrap(), "après apply_enrichments");
        settle(&mut st);
        assert!(!st.needs_resolution().unwrap());
        st.remove_files(&["c.java"]).unwrap();
        assert!(st.needs_resolution().unwrap(), "après remove_files");
        settle(&mut st);
        assert!(!st.needs_resolution().unwrap());
        st.reset_with_pending_files(&[file("z.java")]).unwrap();
        assert!(st.needs_resolution().unwrap(), "après le vidage d'un build");
        settle(&mut st);
        drop(st);

        // Graphe rouvert : la valeur de la clé décide, en écriture comme en lecture seule.
        let db = || Connection::open(db_path(dir.path())).unwrap();
        let hash = || blake3::hash(&std::fs::read(db_path(dir.path())).unwrap());
        let check = |expected: bool, what: &str| {
            let before = hash();
            assert_eq!(
                Store::open_readonly(dir.path())
                    .unwrap()
                    .needs_resolution()
                    .unwrap(),
                expected,
                "lecture seule : {what}"
            );
            assert_eq!(hash(), before, "{what} : graph.db inchangé");
            assert_eq!(
                Store::open_existing(dir.path())
                    .unwrap()
                    .needs_resolution()
                    .unwrap(),
                expected,
                "écriture : {what}"
            );
        };
        check(false, "à jour");
        db().execute(
            "UPDATE meta SET value = 'à résoudre' WHERE key = 'resolution'",
            [],
        )
        .unwrap();
        check(true, "à résoudre");
        db().execute(
            "UPDATE meta SET value = 'à jour' WHERE key = 'resolution'",
            [],
        )
        .unwrap();
        check(false, "à jour de nouveau");
        // Clé absente (schéma 7) : à résoudre, lu sans migration ni écriture.
        downgrade_to_7(dir.path());
        let before = hash();
        let ro = Store::open_readonly(dir.path()).unwrap();
        assert_eq!(ro.opened_schema_version(), 7);
        assert!(ro.needs_resolution().unwrap(), "clé absente");
        drop(ro);
        assert_eq!(hash(), before);
    }

    #[test]
    fn req066_journal_of_removed_files() {
        let dir = tempdir().unwrap();
        let mut st = shared_graph(dir.path());
        st.remove_files(&["a.java"]).unwrap();
        // A et B orphelins supprimés, S partagé conservé.
        assert_eq!(
            log_of(&st),
            expected(
                &[],
                &["type:p.A", "type:p.B"],
                &["type:p.A", "type:p.B", "type:p.S"],
                &["a.java"],
                &["type:p.A", "type:p.B"]
            )
        );
        assert!(st.node_by_id("type:p.S").unwrap().is_some());
        st.remove_files(&["c.java", "inconnu.java"]).unwrap();
        let log = log_of(&st);
        assert!(log.deleted.contains("type:p.S") && log.deleted.contains("type:p.C"));
        assert!(log.files.contains("c.java") && !log.files.contains("inconnu.java"));
        assert!(log.removed_sources.contains("type:p.C"));
    }

    #[test]
    fn req066_failed_transaction_leaves_the_journal_unchanged() {
        let dir = tempdir().unwrap();
        let mut st = shared_graph(dir.path());
        let d = ty("p.D", "a.java");
        st.insert_pending_files(&[file("d.java")]).unwrap();
        st.replace_structure("d.java", &[ty("p.D", "d.java")], &[])
            .unwrap();
        let before = log_of(&st);
        st.conn
            .execute_batch(
                "CREATE TEMP TRIGGER fail_c BEFORE DELETE ON files WHEN old.path = 'c.java'
                 BEGIN SELECT RAISE(ABORT, 'test'); END;",
            )
            .unwrap();
        assert!(st.remove_files(&["a.java", "c.java"]).is_err());
        assert_eq!(log_of(&st), before);
        // Référence refusée : rien n'est journalisé non plus.
        let bad = Ref {
            kind: EdgeKind::Contains,
            ..pref(&d.id, "x", None)
        };
        assert!(st
            .replace_structure("d.java", &[ty("p.D", "d.java")], &[bad])
            .is_err());
        assert_eq!(log_of(&st), before);
    }

    #[test]
    fn req066_dependency_nodes_of_a_pass_are_in_the_next_journal() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("pom.xml")]).unwrap();
        let module = |q: &str| Node::new(NodeKind::Module, q, "m", Some("pom.xml"), None, None);
        let m = module("com.acme:m");
        let dep = |t: &str| Ref {
            kind: EdgeKind::DependsOn,
            ..pref(&m.id, t, None)
        };
        st.replace_structure("pom.xml", std::slice::from_ref(&m), &[dep("org.x:x")])
            .unwrap();
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(
            log_of(&st),
            expected(&["dependency:org.x:x"], &[], &[], &[], &[])
        );
        // Dépendance remplacée : x supprimé, y créé ; le journal de la passe suivante les nomme.
        st.replace_structure("pom.xml", std::slice::from_ref(&m), &[dep("org.y:y")])
            .unwrap();
        crate::resolve::resolve(&mut st).unwrap();
        assert_eq!(
            log_of(&st),
            expected(
                &["dependency:org.y:y"],
                &["dependency:org.x:x"],
                &[],
                &[],
                &[]
            )
        );
        // Passe sans changement : journal vide.
        crate::resolve::resolve(&mut st).unwrap();
        assert!(log_of(&st).is_empty());
    }

    #[test]
    fn req066_read_counters_count_node_and_edge_rows() {
        let dir = tempdir().unwrap();
        let mut st = shared_graph(dir.path());
        // Quatre nœuds (A, B, S, C) et trois liens : A→C, B→S, C→A.
        assert_eq!(st.count_nodes().unwrap(), 4);
        let n_edges = st.edges().unwrap().len();
        assert_eq!(n_edges, 3);
        reset_diagnostics();
        assert_eq!(diagnostics().node_rows_read(), 0);
        assert_eq!(diagnostics().edge_rows_read(), 0);
        st.nodes().unwrap();
        assert_eq!(diagnostics().node_rows_read(), 4);
        st.node_by_id("type:p.A").unwrap();
        st.node_by_id("type:absent").unwrap();
        assert_eq!(diagnostics().node_rows_read(), 5);
        let found = st.nodes_matching("p.A").unwrap();
        // Chaque requête de résolution compte ses lignes rendues.
        // `p.A` : une seule ligne, par `RESOLVE_QUALIFIED` (ni identifiant, ni nom court, ni suffixe
        // à frontière ne correspondent) ; 5 lignes déjà lues.
        assert_eq!(found.len(), 1);
        assert_eq!(diagnostics().node_rows_read(), 5 + 1);
        reset_diagnostics();
        st.edges().unwrap();
        assert_eq!(diagnostics().edge_rows_read(), 3);
        st.edges_at("type:p.A", true).unwrap();
        st.edges_at("type:p.A", false).unwrap();
        assert_eq!(diagnostics().edge_rows_read(), 5);
        assert_eq!(diagnostics().node_rows_read(), 0);
        // Les agrégats ne comptent pas.
        st.count_edges().unwrap();
        st.count_nodes().unwrap();
        st.count_unresolved().unwrap();
        assert_eq!(diagnostics().edge_rows_read(), 5);
        // La lecture du diff de `replace_edges` compte les liens stockés.
        reset_diagnostics();
        st.replace_edges(&[]).unwrap();
        assert_eq!(diagnostics().edge_rows_read(), 3);
        // Passes et références réévaluées.
        reset_diagnostics();
        note_pass(false);
        note_pass(true);
        note_pass(true);
        note_refs_reevaluated(7);
        let d = diagnostics();
        assert_eq!((d.full_passes(), d.incremental_passes()), (1, 2));
        assert_eq!(d.refs_reevaluated(), 7);
        reset_diagnostics();
        assert_eq!(diagnostics(), Diagnostics::default());
        // La passe complète lit les nœuds et les liens de la passe (journal absent : les liens ont
        // été supprimés hors du stockage, une passe incrémentale ne les rétablirait pas).
        st.log = None;
        crate::resolve::resolve(&mut st).unwrap();
        let d = diagnostics();
        // Nœuds : 4 (`nodes()` de la passe, le résumé n'en relit aucun) + 0 (aucun nœud
        // `dependency` lu par `replace_dependencies_tx`). Liens : 0 (diff de `replace_edges_tx` :
        // `replace_edges(&[])` les a tous supprimés ; le résumé de la passe complète est calculé
        // sur les liens de la passe, DEC-078).
        assert_eq!((d.node_rows_read(), d.edge_rows_read()), (4, 0));
    }

    #[test]
    fn req085_ac1_read_only_store_survives_a_migration_done_meanwhile() {
        for version in [6, 5, 7] {
            let dir = tempdir().unwrap();
            drop(rich(dir.path()));
            match version {
                6 => downgrade_to_6(dir.path()),
                5 => downgrade_to_5(dir.path()),
                _ => downgrade_to_7(dir.path()),
            }
            let reference = tempdir().unwrap();
            std::fs::create_dir_all(db_path(reference.path()).parent().unwrap()).unwrap();
            std::fs::copy(db_path(dir.path()), db_path(reference.path())).unwrap();

            let reader = Store::open_readonly(dir.path()).unwrap();
            assert_eq!(reader.opened_schema_version(), version);
            drop(Store::open_existing(dir.path()).unwrap());
            assert_eq!(
                st_user_version(dir.path()),
                SCHEMA_VERSION,
                "depuis {version}"
            );

            let base = Store::open_readonly(reference.path()).unwrap();
            assert_eq!(base.opened_schema_version(), version);
            assert_eq!(
                reader.file_contexts().unwrap(),
                base.file_contexts().unwrap(),
                "schéma {version}"
            );
            assert_eq!(
                reader.refs_with_origin().unwrap(),
                base.refs_with_origin().unwrap(),
                "schéma {version}"
            );
            let (a, b) = (
                crate::resolve::unresolved(&reader).unwrap(),
                crate::resolve::unresolved(&base).unwrap(),
            );
            assert!(!b.is_empty());
            assert_eq!(a, b, "schéma {version}");
            assert_eq!(reader.nodes().unwrap(), base.nodes().unwrap());
            assert_eq!(reader.edges().unwrap(), base.edges().unwrap());
            assert!(!base.files().unwrap().is_empty());
            assert_eq!(reader.files().unwrap(), base.files().unwrap());
            drop(reader);
            let again = Store::open_readonly(dir.path()).unwrap();
            assert_eq!(again.opened_schema_version(), SCHEMA_VERSION);
        }
    }

    #[test]
    fn req085_ac2_read_only_store_keeps_its_snapshot() {
        let dir = tempdir().unwrap();
        drop(rich(dir.path()));
        assert!(!Store::open_or_create(dir.path())
            .unwrap()
            .in_read_snapshot());
        let mut writer = Store::open_existing(dir.path()).unwrap();
        assert!(!writer.in_read_snapshot());

        let reader = Store::open_readonly(dir.path()).unwrap();
        assert!(reader.in_read_snapshot());
        let (nodes, edges, files) = (
            reader.nodes().unwrap(),
            reader.edges().unwrap(),
            reader.files().unwrap(),
        );
        let started = std::time::Instant::now();
        assert_eq!(writer.remove_files(&["B.java"]).unwrap(), 1);
        assert!(started.elapsed() < std::time::Duration::from_secs(4));
        assert_eq!(reader.nodes().unwrap(), nodes);
        assert_eq!(reader.edges().unwrap(), edges);
        assert_eq!(reader.files().unwrap(), files);
        assert!(reader.in_read_snapshot());
        drop(reader);
        let after = Store::open_readonly(dir.path()).unwrap();
        assert!(after.files().unwrap().len() < files.len());
        assert!(after.nodes().unwrap().len() < nodes.len());
    }

    // REQ-098, AC-098-5 : vérification seule, sans suivre de lien.
    #[cfg(unix)]
    mod symlink_guard {
        use super::*;
        use std::os::unix::fs::symlink;

        fn msg(r: Result<()>) -> String {
            match r {
                Err(Error::Message(m)) => m,
                other => panic!("erreur attendue, obtenu {other:?}"),
            }
        }

        fn expected(rel: &str) -> String {
            format!("{rel} est un lien symbolique ; supprimez-le")
        }

        #[test]
        fn req098_ac5_absent_ou_reel_est_accepte() {
            let repo = tempdir().unwrap();
            ensure_no_symlink(repo.path()).unwrap();
            std::fs::create_dir(repo.path().join(".nephila")).unwrap();
            ensure_no_symlink(repo.path()).unwrap();
            std::fs::write(repo.path().join(".nephila/graph.db"), "x").unwrap();
            std::fs::write(repo.path().join(".nephila/lock"), "").unwrap();
            ensure_no_symlink(repo.path()).unwrap();
        }

        #[test]
        fn req098_ac5_nephila_lien_nomme_nephila_seul() {
            let repo = tempdir().unwrap();
            let victim = tempdir().unwrap();
            symlink(victim.path().join("graph.db"), victim.path().join("lock")).unwrap();
            symlink(victim.path().join("x"), victim.path().join("graph.db")).unwrap();
            symlink(victim.path(), repo.path().join(".nephila")).unwrap();
            assert_eq!(msg(ensure_no_symlink(repo.path())), expected(".nephila"));
        }

        #[test]
        fn req098_ac5_nephila_lien_vers_absent() {
            let repo = tempdir().unwrap();
            symlink("/nonexistent-nephila-target", repo.path().join(".nephila")).unwrap();
            assert_eq!(msg(ensure_no_symlink(repo.path())), expected(".nephila"));
        }

        #[test]
        fn req098_ac5_chaque_fichier_en_lien_est_nomme() {
            for name in [
                "graph.db",
                "lock",
                "graph.db-wal",
                "graph.db-shm",
                "graph.db-journal",
            ] {
                let repo = tempdir().unwrap();
                std::fs::create_dir(repo.path().join(".nephila")).unwrap();
                symlink(
                    "/nonexistent-nephila-target",
                    repo.path().join(".nephila").join(name),
                )
                .unwrap();
                assert_eq!(
                    msg(ensure_no_symlink(repo.path())),
                    expected(&format!(".nephila/{name}"))
                );
            }
        }

        #[test]
        fn req098_ac5_ordre_fixe_graph_db_avant_lock() {
            let repo = tempdir().unwrap();
            std::fs::create_dir(repo.path().join(".nephila")).unwrap();
            symlink("/nonexistent-a", repo.path().join(".nephila/lock")).unwrap();
            symlink("/nonexistent-b", repo.path().join(".nephila/graph.db")).unwrap();
            assert_eq!(
                msg(ensure_no_symlink(repo.path())),
                expected(".nephila/graph.db")
            );
        }

        #[test]
        fn req098_ac5_les_trois_ouvertures_et_le_verrou_refusent() {
            let repo = tempdir().unwrap();
            let victim = tempdir().unwrap();
            symlink(victim.path(), repo.path().join(".nephila")).unwrap();
            let want = expected(".nephila");
            assert_eq!(msg(Store::open_or_create(repo.path()).map(|_| ())), want);
            assert_eq!(msg(Store::open_existing(repo.path()).map(|_| ())), want);
            assert_eq!(msg(Store::open_readonly(repo.path()).map(|_| ())), want);
            assert_eq!(
                msg(crate::index::lock::RepoLock::acquire(repo.path()).map(|_| ())),
                want
            );
            assert_eq!(std::fs::read_dir(victim.path()).unwrap().count(), 0);
        }
    }

    // --- REQ-131 : charge utile d'enrichissement versionnée ---

    fn r131_prepared(path: &str, q: &str) -> PreparedStructure {
        PreparedStructure {
            path: path.to_string(),
            nodes: vec![ty(q, path)],
            refs: vec![],
            context: None,
            dropped: 0,
        }
    }

    /// Base avec `n` fichiers `f<i>.java` (type `p.F<i>`) enrichis (résumé « s<i> »), hash `h`.
    fn r131_enriched_store(dir: &Path, n: usize) -> Store {
        let mut st = Store::open_or_create(dir).unwrap();
        let files: Vec<FileRecord> = (0..n).map(|i| file(&format!("f{i}.java"))).collect();
        st.insert_files(&files).unwrap();
        for i in 0..n {
            let path = format!("f{i}.java");
            let node = ty(&format!("p.F{i}"), &path);
            st.replace_structure(&path, std::slice::from_ref(&node), &[])
                .unwrap();
            st.apply_enrichment(
                &path,
                "h",
                "m",
                "français",
                &[(node.id.clone(), format!("s{i}"))],
                &[],
                &[],
            )
            .unwrap();
        }
        st
    }

    fn r131_set_payload(st: &Store, path: &str, payload: &str) {
        st.conn
            .execute(
                "UPDATE enrichments SET payload = ?2 WHERE path = ?1",
                params![path, payload],
            )
            .unwrap();
    }

    fn r131_payload_of(st: &Store, path: &str) -> String {
        st.conn
            .query_row(
                "SELECT payload FROM enrichments WHERE path = ?1",
                [path],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn r131_entries(st: &Store) -> i64 {
        st.conn
            .query_row("SELECT COUNT(*) FROM enrichments", [], |r| r.get(0))
            .unwrap()
    }

    fn r131_summary_of_node(st: &Store, q: &str) -> Option<String> {
        st.node_by_id(&format!("type:{q}"))
            .unwrap()
            .and_then(|n| n.summary)
    }

    /// Réécrit les structures des `n` premiers fichiers, en non-fraîche ou en fraîche.
    fn r131_rewrite(st: &mut Store, n: usize, fresh: bool) -> WrittenStructures {
        if fresh {
            let files: Vec<FileRecord> = (0..n).map(|i| file(&format!("f{i}.java"))).collect();
            st.reset_with_pending_files(&files).unwrap();
        }
        let items: Vec<PreparedStructure> = (0..n)
            .map(|i| r131_prepared(&format!("f{i}.java"), &format!("p.F{i}")))
            .collect();
        st.write_prepared(&items).unwrap()
    }

    #[test]
    fn req131_ac1_payload_is_written_with_v_1_and_reapplied() {
        let dir = tempdir().unwrap();
        let mut st = r131_enriched_store(dir.path(), 1);
        assert!(r131_payload_of(&st, "f0.java").contains("\"v\":1"));
        let w = r131_rewrite(&mut st, 1, false);
        assert_eq!((w.reapplied, w.unreadable), (1, 0));
        assert_eq!(r131_summary_of_node(&st, "p.F0").as_deref(), Some("s0"));
    }

    #[test]
    fn req131_ac2_payload_without_v_is_reapplied_and_not_counted() {
        for fresh in [false, true] {
            let dir = tempdir().unwrap();
            let mut st = r131_enriched_store(dir.path(), 1);
            let id = "type:p.F0";
            r131_set_payload(
                &st,
                "f0.java",
                &format!("{{\"summaries\":[[\"{id}\",\"old\"]],\"concepts\":[],\"refs\":[]}}"),
            );
            let w = r131_rewrite(&mut st, 1, fresh);
            assert_eq!((w.reapplied, w.unreadable), (1, 0), "fresh={fresh}");
            assert_eq!(r131_summary_of_node(&st, "p.F0").as_deref(), Some("old"));
            assert_eq!(r131_entries(&st), 1);
        }
    }

    #[test]
    fn req131_ac3_unreadable_payloads_are_dropped_and_counted() {
        for fresh in [false, true] {
            let dir = tempdir().unwrap();
            let mut st = r131_enriched_store(dir.path(), 4);
            r131_set_payload(&st, "f0.java", "{");
            r131_set_payload(
                &st,
                "f1.java",
                "{\"v\":2,\"summaries\":[],\"concepts\":[],\"refs\":[]}",
            );
            r131_set_payload(&st, "f2.java", "{\"summaries\":5}");
            // Quatrième : empreinte différente, gardée et non comptée (DEC-190).
            st.conn
                .execute(
                    "UPDATE enrichments SET content_hash = 'x' WHERE path = 'f3.java'",
                    [],
                )
                .unwrap();
            let w = r131_rewrite(&mut st, 4, fresh);
            assert_eq!((w.reapplied, w.unreadable), (0, 3), "fresh={fresh}");
            assert_eq!(r131_entries(&st), 1);
            for i in 0..4 {
                assert_eq!(r131_summary_of_node(&st, &format!("p.F{i}")), None);
            }
        }
    }

    // ---- Schéma 9 : tables des communautés (REQ-147, DEC-120) ----

    fn tid(q: &str) -> String {
        crate::model::node_id(NodeKind::Type, q)
    }

    fn crow(id: i64, label: &str, pivot: &str, size: i64, cohesion: f64) -> CommunityRow {
        CommunityRow {
            id,
            label: label.to_string(),
            pivot: pivot.to_string(),
            size,
            cohesion,
            description: None,
        }
    }

    fn write_communities(st: &mut Store, rows: &[CommunityRow], members: &[(&str, i64)]) {
        let members: Vec<(String, i64)> = members.iter().map(|(n, c)| (tid(n), *c)).collect();
        let tx = st.conn.transaction().unwrap();
        replace_communities_tx(&tx, rows, &members).unwrap();
        tx.commit().unwrap();
    }

    #[test]
    fn req147_schema9_insert_then_replace_communities() {
        let dir = tempdir().unwrap();
        let mut st = rich(dir.path());
        assert!(!st.communities_computed().unwrap());
        assert!(st.community_list().unwrap().is_empty());
        write_communities(
            &mut st,
            &[
                crow(2, "B", &tid("p.B"), 1, 0.0),
                crow(1, "A", &tid("p.A"), 2, 0.5),
            ],
            &[("p.A", 1), ("p.Shared", 1), ("p.B", 2)],
        );
        assert!(st.communities_computed().unwrap());
        let list = st.community_list().unwrap();
        assert_eq!(
            list,
            vec![
                crow(1, "A", &tid("p.A"), 2, 0.5),
                crow(2, "B", &tid("p.B"), 1, 0.0)
            ]
        );
        assert_eq!(st.community(1).unwrap(), Some(list[0].clone()));
        assert_eq!(st.community(9).unwrap(), None);
        assert_eq!(st.community_of(&tid("p.Shared")).unwrap(), Some(1));
        assert_eq!(st.community_of(&tid("p.C")).unwrap(), None);
        let ids: Vec<String> = st
            .community_members(1)
            .unwrap()
            .into_iter()
            .map(|n| n.id)
            .collect();
        assert_eq!(ids, vec![tid("p.A"), tid("p.Shared")]);
        // Le remplacement vide d'abord.
        write_communities(&mut st, &[crow(1, "C", &tid("p.C"), 1, 1.0)], &[("p.C", 1)]);
        assert_eq!(
            st.community_list().unwrap(),
            vec![crow(1, "C", &tid("p.C"), 1, 1.0)]
        );
        assert_eq!(st.community_of(&tid("p.A")).unwrap(), None);
        assert_eq!(st.community_of(&tid("p.C")).unwrap(), Some(1));
        assert_eq!(st.count("node_communities").unwrap(), 1);
    }

    #[test]
    fn req147_schema9_node_removal_cascades_to_node_communities() {
        let dir = tempdir().unwrap();
        let mut st = rich(dir.path());
        write_communities(
            &mut st,
            &[crow(1, "C", &tid("p.C"), 1, 1.0)],
            &[("p.C", 1), ("p.A", 1)],
        );
        assert!(st.remove_file("C.md").unwrap());
        assert_eq!(st.community_of(&tid("p.C")).unwrap(), None);
        assert_eq!(st.community_of(&tid("p.A")).unwrap(), Some(1));
        assert_eq!(st.count("node_communities").unwrap(), 1);
    }

    #[test]
    fn req147_schema9_reset_empties_both_tables() {
        let dir = tempdir().unwrap();
        let mut st = rich(dir.path());
        write_communities(&mut st, &[crow(1, "A", &tid("p.A"), 1, 1.0)], &[("p.A", 1)]);
        st.reset_with_pending_files(&[file("A.java")]).unwrap();
        assert_eq!(st.count("communities").unwrap(), 0);
        assert_eq!(st.count("node_communities").unwrap(), 0);
        assert!(!st.communities_computed().unwrap());
    }

    #[test]
    fn req147_schema9_empty_graph_done_counts_as_computed() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        // Graphe neuf, à résoudre : non calculées.
        assert!(!st.communities_computed().unwrap());
        {
            let tx = st.conn.transaction().unwrap();
            set_resolution_tx(&tx, RESOLUTION_DONE).unwrap();
            tx.commit().unwrap();
        }
        assert!(st.communities_computed().unwrap());
        assert!(st.community_list().unwrap().is_empty());
    }

    fn table_shape(
        st: &Store,
        table: &str,
    ) -> Vec<(i64, String, String, i64, Option<String>, i64)> {
        let mut q = st
            .conn
            .prepare(&format!(
                "SELECT cid, name, type, \"notnull\", dflt_value, pk FROM pragma_table_info('{table}') ORDER BY cid"
            ))
            .unwrap();
        q.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
            ))
        })
        .unwrap()
        .map(|r| r.unwrap())
        .collect()
    }

    #[test]
    fn req147_schema9_migrated_graph_has_the_same_master_as_a_fresh_one() {
        for existing in [false, true] {
            let fresh_dir = tempdir().unwrap();
            let fresh = rich(fresh_dir.path());
            let (_dir, migrated, _) = migrated_from(8, existing);
            assert_eq!(objects(&migrated), objects(&fresh));
            for t in ["communities", "node_communities"] {
                let shape = table_shape(&fresh, t);
                assert!(!shape.is_empty());
                assert_eq!(table_shape(&migrated, t), shape, "{t}");
            }
            let names = ["id", "label", "pivot", "size", "cohesion", "description"];
            let got: Vec<String> = table_shape(&migrated, "communities")
                .into_iter()
                .map(|c| c.1)
                .collect();
            assert_eq!(got, names);
            // Sans index autre que ceux créés par les clés primaires.
            let idx: i64 = migrated
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE type = 'index' AND tbl_name IN ('communities', 'node_communities') AND sql IS NOT NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(idx, 0);
            assert!(!migrated.communities_computed().unwrap());
        }
    }

    #[test]
    fn req147_ac10_node_communities_without_rowid() {
        let table_sql = |st: &Store| -> String {
            st.conn
                .query_row(
                    "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'node_communities'",
                    [],
                    |r| r.get(0),
                )
                .unwrap()
        };
        let fresh_dir = tempdir().unwrap();
        let fresh = rich(fresh_dir.path());
        let (_dir, migrated, _) = migrated_from(8, true);
        for st in [&fresh, &migrated] {
            let wr: i64 = st
                .conn
                .query_row(
                    "SELECT wr FROM pragma_table_list WHERE name = 'node_communities'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(wr, 1);
            let auto: i64 = st
                .conn
                .query_row(
                    "SELECT count(*) FROM sqlite_master WHERE name LIKE 'sqlite_autoindex_node_communities%'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(auto, 0);
        }
        assert_eq!(table_sql(&fresh), table_sql(&migrated));
    }

    #[test]
    fn req147_schema9_schema8_read_only_reports_not_computed_without_error() {
        for version in [8, 7, 6, 5] {
            let dir = tempdir().unwrap();
            drop(rich(dir.path()));
            match version {
                8 => downgrade_to_8(dir.path()),
                7 => downgrade_to_7(dir.path()),
                6 => downgrade_to_6(dir.path()),
                _ => downgrade_to_5(dir.path()),
            }
            let st = Store::open_readonly(dir.path()).unwrap();
            assert_eq!(st.opened_schema_version(), version);
            assert!(!st.communities_computed().unwrap());
            assert!(st.community_list().unwrap().is_empty());
            assert_eq!(st.community(1).unwrap(), None);
            assert_eq!(st.community_of(&tid("p.A")).unwrap(), None);
            assert!(st.community_members(1).unwrap().is_empty());
        }
    }

    /// Fichier à un nœud documenté (`t`) et un nœud sans doc (`m`).
    type DocItems = Vec<(String, Vec<Node>, Vec<Ref>)>;

    fn doc_items() -> (DocItems, String, String) {
        let t = Node::new(
            NodeKind::Type,
            "p.T",
            "T",
            Some("T.java"),
            Some(SubKind::Class),
            Some("Doc de T."),
        );
        let m = Node::new(NodeKind::Method, "p.T.m", "m", Some("T.java"), None, None);
        let (tid, mid) = (t.id.clone(), m.id.clone());
        (vec![("T.java".into(), vec![t, m], vec![])], tid, mid)
    }

    fn summary_of(st: &Store, id: &str) -> Option<String> {
        st.nodes()
            .unwrap()
            .into_iter()
            .find(|n| n.id == id)
            .unwrap()
            .summary
    }

    fn doc_column(st: &Store) -> Vec<(String, Option<String>)> {
        let mut q = st
            .conn
            .prepare("SELECT node, doc FROM declarations ORDER BY node")
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn req244_ac6_enrichment_never_changes_the_doc() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("T.java")]).unwrap();
        let (items, t, m) = doc_items();
        st.replace_structures(&items).unwrap();
        assert_eq!(summary_of(&st, &t).as_deref(), Some("Doc de T."));
        assert_eq!(summary_of(&st, &m), None);
        let apply = |st: &mut Store, s: &[(String, String)]| {
            st.apply_enrichment("T.java", "h", "m", "français", s, &[], &[])
                .unwrap()
        };
        apply(&mut st, &[(m.clone(), "Rôle de m.".into())]);
        assert_eq!(summary_of(&st, &t).as_deref(), Some("Doc de T."));
        assert_eq!(summary_of(&st, &m).as_deref(), Some("Rôle de m."));
        // Aucun résumé : la doc reste, l'autre résumé est effacé.
        apply(&mut st, &[]);
        assert_eq!(summary_of(&st, &t).as_deref(), Some("Doc de T."));
        assert_eq!(summary_of(&st, &m), None);
        assert_eq!(
            doc_column(&st),
            [(m.clone(), None), (t.clone(), Some("Doc de T.".into()))]
        );
    }

    #[test]
    fn req244_ac6_kept_enrichment_with_a_summary_for_the_documented_node_is_reapplied() {
        for fresh in [false, true] {
            let dir = tempdir().unwrap();
            let mut st = Store::open_or_create(dir.path()).unwrap();
            st.insert_pending_files(&[file("T.java")]).unwrap();
            let (items, t, m) = doc_items();
            st.replace_structures(&items).unwrap();
            st.apply_enrichment(
                "T.java",
                "h",
                "m",
                "français",
                &[(t.clone(), "Résumé LLM de T.".into())],
                &[],
                &[],
            )
            .unwrap();
            assert_eq!(summary_of(&st, &t).as_deref(), Some("Résumé LLM de T."));
            if fresh {
                st.reset_with_pending_files(&[file("T.java")]).unwrap();
            } else {
                st.insert_files(&[file("T.java")]).unwrap();
            }
            st.replace_structures(&items).unwrap();
            assert_eq!(
                summary_of(&st, &t).as_deref(),
                Some("Résumé LLM de T."),
                "fresh={fresh}"
            );
            assert_eq!(summary_of(&st, &m), None);
            // La colonne garde la phrase d'origine.
            assert_eq!(
                doc_column(&st)
                    .into_iter()
                    .find(|(n, _)| *n == t)
                    .unwrap()
                    .1
                    .as_deref(),
                Some("Doc de T."),
                "fresh={fresh}"
            );
        }
    }

    #[test]
    fn req244_ac6_kept_enrichment_without_summary_keeps_the_doc_on_a_fresh_base() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("T.java")]).unwrap();
        let (items, t, m) = doc_items();
        st.replace_structures(&items).unwrap();
        st.apply_enrichment(
            "T.java",
            "h",
            "m",
            "français",
            &[(m.clone(), "Rôle de m.".into())],
            &[],
            &[],
        )
        .unwrap();
        st.reset_with_pending_files(&[file("T.java")]).unwrap();
        st.replace_structures(&items).unwrap();
        assert_eq!(summary_of(&st, &t).as_deref(), Some("Doc de T."));
        assert_eq!(summary_of(&st, &m).as_deref(), Some("Rôle de m."));
    }

    #[test]
    fn req245_ac4_new_graph_is_schema_17_and_schema_18_is_refused() {
        let dir = tempdir().unwrap();
        let st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(SCHEMA_VERSION, 17);
        assert_eq!(st.schema_version().unwrap(), 17);
        drop(st);
        Connection::open(db_path(dir.path()))
            .unwrap()
            .execute_batch("PRAGMA user_version = 18")
            .unwrap();
        let e = Store::open_or_create(dir.path()).err().unwrap().to_string();
        assert!(
            e.contains("version de schéma du graphe non prise en charge (18"),
            "{e}"
        );
        assert!(Store::open_readonly(dir.path()).is_err());
        assert_eq!(st_user_version(dir.path()), 18);
    }

    // ---- REQ-258 : plusieurs enrichissements conservés par chemin (DEC-190) ----

    fn r258_write(st: &mut Store, hash: &str, model: &str, language: &str, summary: &str) {
        st.apply_enrichment(
            "a.md",
            hash,
            model,
            language,
            &[("type:p.A".into(), summary.into())],
            &[],
            &[],
        )
        .unwrap();
    }

    fn r258_store() -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        (dir, st)
    }

    /// (modèle, langue, version, `used_at`) de chaque entrée de `a.md`, triées par `used_at`.
    fn r258_rows(st: &Store) -> Vec<(String, String, i64, i64)> {
        let mut q = st
            .conn
            .prepare(
                "SELECT model, language, prompt_version, used_at FROM enrichments
                 WHERE path = 'a.md' ORDER BY used_at, rowid",
            )
            .unwrap();
        q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// Vieillit les `used_at` existants (millisecondes) : la prochaine écriture est strictement plus
    /// récente, sans attente réelle.
    fn r258_pause(st: &Store) {
        st.conn
            .execute("UPDATE enrichments SET used_at = used_at - 1000", [])
            .unwrap();
    }

    #[test]
    fn req258_ac1_one_entry_per_full_key_with_used_at_of_the_latest_write() {
        let (_d, mut st) = r258_store();
        r258_write(&mut st, "h", "a", "français", "SA");
        r258_pause(&st);
        r258_write(&mut st, "h", "b", "français", "SB1");
        assert_eq!(r258_rows(&st).len(), 2);
        r258_pause(&st);
        r258_write(&mut st, "h", "b", "français", "SB2");
        let rows = r258_rows(&st);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[1].0, "b");
        assert!(rows[1].3 > rows[0].3);
        let payload: String = st
            .conn
            .query_row(
                "SELECT payload FROM enrichments WHERE model = 'b'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(payload.contains("SB2") && !payload.contains("SB1"));
        r258_pause(&st);
        r258_write(&mut st, "h", "b", "English", "SE");
        let rows = r258_rows(&st);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[2].1, "English");
        // Version du prompt différente (écrite en SQL) : entrée distincte.
        st.conn
            .execute(
                "UPDATE enrichments SET prompt_version = prompt_version + 100 WHERE model = 'a'",
                [],
            )
            .unwrap();
        r258_pause(&st);
        r258_write(&mut st, "h", "a", "français", "SA2");
        let rows = r258_rows(&st);
        assert_eq!(rows.len(), 4);
        let max = rows.iter().map(|r| r.3).max().unwrap();
        assert_eq!(rows.last().unwrap().3, max);
        assert_eq!(rows.iter().filter(|r| r.3 == max).count(), 1);
    }

    fn r258_two_models() -> (tempfile::TempDir, Store) {
        let (d, mut st) = r258_store();
        r258_write(&mut st, "h", "a", "français", "SA");
        r258_pause(&st);
        r258_write(&mut st, "h", "b", "français", "SB");
        // Entrée d'un autre contenu, la plus récente de toutes.
        r258_pause(&st);
        r258_write(&mut st, "h2", "a", "français", "SA-h2");
        (d, st)
    }

    fn r258_used_at(st: &Store, model: &str, hash: &str) -> i64 {
        st.conn
            .query_row(
                "SELECT used_at FROM enrichments WHERE model = ?1 AND content_hash = ?2",
                params![model, hash],
                |r| r.get(0),
            )
            .unwrap()
    }

    #[test]
    fn req258_ac2_analysis_picks_the_current_key_else_the_most_recent_entry() {
        for fresh in [false, true] {
            // Modèle enregistré `a` : « SA », même si `b` est plus récent.
            let (_d, mut st) = r258_two_models();
            st.set_enrich_model("a").unwrap();
            st.set_enrich_language("français").unwrap();
            r258_pause(&st);
            let h2_before = r258_used_at(&st, "a", "h2");
            let b_before = r258_used_at(&st, "b", "h");
            if fresh {
                st.reset_with_pending_files(&[file("a.md")]).unwrap();
            }
            st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
                .unwrap();
            assert_eq!(r131_summary_of_node(&st, "p.A").as_deref(), Some("SA"));
            assert!(r258_used_at(&st, "a", "h") > b_before, "fresh={fresh}");
            // Entrée d'un autre contenu : ni lue ni modifiée.
            assert_eq!(r258_used_at(&st, "a", "h2"), h2_before);
            assert_eq!(r258_rows(&st).len(), 3);

            // Sans modèle enregistré : la plus récente du contenu, « SB ».
            let (_d, mut st) = r258_two_models();
            st.conn
                .execute("DELETE FROM meta WHERE key = 'enrich_model'", [])
                .unwrap();
            if fresh {
                st.reset_with_pending_files(&[file("a.md")]).unwrap();
            }
            st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
                .unwrap();
            assert_eq!(r131_summary_of_node(&st, "p.A").as_deref(), Some("SB"));
        }
    }

    #[test]
    fn req258_ac2_files_to_enrich_depends_on_the_model_of_an_entry() {
        let (_d, mut st) = r258_two_models();
        st.set_enrich_model("a").unwrap();
        assert!(st.files_to_enrich().unwrap().is_empty());
        st.set_enrich_model("c").unwrap();
        assert_eq!(st.files_to_enrich().unwrap().len(), 1);
        // Une entrée d'une autre version du prompt ne rend pas le fichier « à enrichir » si une
        // autre entrée a la bonne version.
        st.set_enrich_model("a").unwrap();
        st.conn
            .execute(
                "UPDATE enrichments SET prompt_version = 99 WHERE model = 'b'",
                [],
            )
            .unwrap();
        assert!(st.files_to_enrich().unwrap().is_empty());
    }

    #[test]
    fn req258_ac3_prune_keeps_the_three_most_recent_entries_per_path() {
        let (_d, mut st) = r258_store();
        for h in ["h1", "h2", "h3", "h4"] {
            r258_write(&mut st, h, "m", "français", h);
            r258_pause(&st);
        }
        assert_eq!(r258_rows(&st).len(), 4);
        assert_eq!(st.prune_enrichments().unwrap(), 1);
        let hashes: Vec<String> = st
            .conn
            .prepare("SELECT content_hash FROM enrichments ORDER BY used_at")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect();
        assert_eq!(hashes, ["h2", "h3", "h4"]);
        // Le contenu enregistré est `h` : aucune entrée appliquée.
        assert_eq!(st.enrichment_entry("a.md").unwrap(), None);
        let mut modified = file("a.md");
        modified.hash = "h3".into();
        st.insert_files(&[modified]).unwrap();
        assert_eq!(
            st.enrichment_entry("a.md").unwrap().unwrap().content_hash,
            "h3"
        );
        assert_eq!(st.enriched_hash("a.md").unwrap().as_deref(), Some("h3"));
        // Chemin absent de `files` : toutes ses entrées sont retirées.
        st.remove_file("a.md").unwrap();
        assert_eq!(st.prune_enrichments().unwrap(), 3);
        assert!(r258_rows(&st).is_empty());
    }

    #[test]
    fn req258_ac7_count_enriched_with_other_model_looks_for_the_requested_model() {
        let (_d, mut st) = r258_store();
        let scope = EnrichScope::default();
        r258_write(&mut st, "h", "m-old", "français", "S");
        assert_eq!(
            st.count_enriched_with_other_model(&["m-projet".into()], true, &scope)
                .unwrap(),
            1
        );
        r258_write(&mut st, "h", "m-projet", "français", "S");
        assert_eq!(
            st.count_enriched_with_other_model(&["m-projet".into()], true, &scope)
                .unwrap(),
            0
        );
    }
    fn names(n: &[&str]) -> Vec<String> {
        n.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn req277_ac7_count_enriched_with_other_model_accepts_equivalent_names() {
        let (_d, mut st) = r258_store();
        let scope = EnrichScope::default();
        r258_write(&mut st, "h", "m-old", "français", "S");
        let count = |n: &[&str]| {
            st.count_enriched_with_other_model(&names(n), true, &scope)
                .unwrap()
        };
        assert_eq!(count(&["m-old", "m-projet"]), 0);
        assert_eq!(count(&["m-projet"]), 1);
    }

    #[test]
    fn req277_ac3_files_to_enrich_compares_with_the_registered_names() {
        let (_d, mut st) = r258_store();
        r258_write(&mut st, "h", "m-a", "français", "S");
        st.set_enrich_model("m-b").unwrap();
        st.set_enrich_language("français").unwrap();
        // Sans la clé : comparaison à la lettre.
        assert_eq!(st.files_to_enrich().unwrap().len(), 1);
        st.set_enrich_model_names(&names(&["m-b", "m-a"])).unwrap();
        assert_eq!(
            st.enrich_model_names().unwrap(),
            names(&["m-a", "m-b"]),
            "liste triée"
        );
        assert!(st.files_to_enrich().unwrap().is_empty());
        // Un seul nom : la clé est retirée.
        st.set_enrich_model_names(&names(&["m-b"])).unwrap();
        assert_eq!(st.enrich_model_names().unwrap(), names(&["m-b"]));
        let n: i64 = st
            .conn
            .query_row(
                "SELECT COUNT(*) FROM meta WHERE key = 'enrich_model_aliases'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
        assert_eq!(st.files_to_enrich().unwrap().len(), 1);
        // Les réglages donnés portent leur liste.
        let scope = EnrichScope::default();
        assert!(st
            .files_to_enrich_for(
                Some(&names(&["m-a", "m-b"])),
                Some("français"),
                true,
                &scope
            )
            .unwrap()
            .is_empty());
    }

    #[test]
    fn req277_ac10_pick_entry_and_unapplied_entries_use_the_names() {
        let (_d, mut st) = r258_store();
        r258_write(&mut st, "h", "m-a", "français", "SA");
        r258_pause(&st);
        r258_write(&mut st, "h", "m-c", "français", "SC");
        st.set_enrich_model("m-b").unwrap();
        st.set_enrich_language("français").unwrap();
        assert!(st.paths_with_unapplied_current_entry().unwrap().is_empty());
        st.set_enrich_model_names(&names(&["m-a", "m-b"])).unwrap();
        assert_eq!(
            st.paths_with_unapplied_current_entry().unwrap(),
            vec!["a.md".to_string()]
        );
        st.replace_structure("a.md", &[ty("p.A", "a.md")], &[])
            .unwrap();
        assert_eq!(r131_summary_of_node(&st, "p.A").as_deref(), Some("SA"));
    }

    #[test]
    fn req277_ac3_reset_keeps_the_registered_names() {
        let (_d, mut st) = r258_store();
        st.set_enrich_model("m-b").unwrap();
        st.set_enrich_model_names(&names(&["m-a", "m-b"])).unwrap();
        st.reset_with_pending_files(&[file("a.md")]).unwrap();
        assert_eq!(st.enrich_model_names().unwrap(), names(&["m-a", "m-b"]));
    }
    // ---- REQ-289 / REQ-290 : résumés écartés, `nodes_hash`, marque « à enrichir » (DEC-222) ----

    fn r290_prepared(path: &str, nodes: Vec<Node>) -> PreparedStructure {
        PreparedStructure {
            path: path.to_string(),
            nodes,
            refs: vec![],
            context: None,
            dropped: 0,
        }
    }

    fn r290_types(names: &[&str]) -> Vec<Node> {
        names
            .iter()
            .map(|q| ty(&format!("p.{q}"), "a.md"))
            .collect()
    }

    fn r290_id(q: &str) -> String {
        format!("type:p.{q}")
    }

    /// Base avec `a.md` (hash `h`) de nœuds `names`, enrichi des seuls résumés `summarized`.
    fn r290_store(names: &[&str], summarized: &[&str]) -> (tempfile::TempDir, Store) {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        st.insert_pending_files(&[file("a.md")]).unwrap();
        st.replace_structure("a.md", &r290_types(names), &[])
            .unwrap();
        let sums: Vec<(String, String)> = summarized
            .iter()
            .map(|q| (r290_id(q), format!("résumé {q}")))
            .collect();
        st.apply_enrichment("a.md", "h", "m", "français", &sums, &[], &[])
            .unwrap();
        (dir, st)
    }

    /// Réécrit la structure de `a.md`, sur base générale ou fraîche.
    fn r290_rewrite(st: &mut Store, nodes: Vec<Node>, fresh: bool) -> WrittenStructures {
        if fresh {
            st.reset_with_pending_files(&[file("a.md")]).unwrap();
        }
        st.write_prepared(&[r290_prepared("a.md", nodes)]).unwrap()
    }

    fn r290_hash(st: &Store) -> Option<String> {
        st.conn
            .query_row(
                "SELECT nodes_hash FROM enrichments WHERE path = 'a.md'",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    /// Empreinte attendue, écrite à la main : blake3 de la liste jointe par des sauts de ligne.
    fn r290_expected(joined: &str) -> String {
        blake3::hash(joined.as_bytes()).to_hex().to_string()
    }

    fn r290_summary(st: &Store, q: &str) -> Option<String> {
        st.node_by_id(&r290_id(q)).unwrap().and_then(|n| n.summary)
    }

    #[test]
    fn req289_ac1_discarded_summaries_are_counted_on_both_paths() {
        for fresh in [false, true] {
            let (_d, mut st) = r290_store(&["a", "b", "c"], &["a", "b", "c"]);
            let w = r290_rewrite(&mut st, r290_types(&["a", "b2", "c2"]), fresh);
            assert_eq!((w.reapplied, w.discarded), (1, 2), "fresh={fresh}");
            assert_eq!(r290_summary(&st, "a").as_deref(), Some("résumé a"));
            assert_eq!(r290_summary(&st, "b2"), None);
            let (_d, mut st) = r290_store(&["a", "b", "c"], &["a", "b", "c"]);
            let w = r290_rewrite(&mut st, r290_types(&["a", "b", "c"]), fresh);
            assert_eq!((w.reapplied, w.discarded), (1, 0), "fresh={fresh}");
        }
    }

    #[test]
    fn req290_ac1_entry_is_marked_when_a_node_is_missing_and_the_list_changed() {
        for fresh in [false, true] {
            let (_d, mut st) = r290_store(&["a", "b"], &["a", "b"]);
            let a = r290_id("a");
            let b = r290_id("b");
            assert_eq!(
                r290_hash(&st).as_deref(),
                Some(r290_expected(&format!("{a}\n{b}")).as_str())
            );
            assert!(st.files_to_enrich().unwrap().is_empty());
            let w = r290_rewrite(&mut st, r290_types(&["a", "b2"]), fresh);
            assert_eq!(w.reapplied, 1);
            assert_eq!(r290_hash(&st), None, "fresh={fresh}");
            let todo: Vec<String> = st
                .files_to_enrich()
                .unwrap()
                .into_iter()
                .map(|f| f.path)
                .collect();
            assert_eq!(todo, vec!["a.md".to_string()], "fresh={fresh}");
            assert_eq!(st.count_files_to_enrich().unwrap(), 1);
            assert_eq!(r290_summary(&st, "b2"), None);
            assert_eq!(r290_summary(&st, "a").as_deref(), Some("résumé a"));
        }
    }

    #[test]
    fn req290_ac2_omitted_node_documented_node_package_and_key_do_not_mark() {
        for fresh in [false, true] {
            // Nœud omis par le modèle à l'essai : même liste, aucune marque.
            let (_d, mut st) = r290_store(&["a", "b"], &["a"]);
            r290_rewrite(&mut st, r290_types(&["a", "b"]), fresh);
            assert!(r290_hash(&st).is_some(), "fresh={fresh}");
            assert!(st.files_to_enrich().unwrap().is_empty());
            // Nœud documenté sans résumé : non manquant, la liste a pourtant changé.
            let (_d, mut st) = r290_store(&["a"], &["a"]);
            let mut nodes = r290_types(&["a"]);
            nodes.push(Node::new(
                NodeKind::Type,
                "p.b",
                "b",
                Some("a.md"),
                Some(SubKind::Class),
                Some("Doc de b."),
            ));
            r290_rewrite(&mut st, nodes, fresh);
            assert!(r290_hash(&st).is_some(), "documenté, fresh={fresh}");
            // Packages et clés sans résumé : non enrichissables.
            let (_d, mut st) = r290_store(&["a"], &["a"]);
            let mut nodes = r290_types(&["a"]);
            nodes.push(Node::new(NodeKind::Package, "p", "p", None, None, None));
            nodes.push(Node::new(NodeKind::Key, "k.x", "x", None, None, None));
            r290_rewrite(&mut st, nodes, fresh);
            assert!(r290_hash(&st).is_some(), "package et clé, fresh={fresh}");
            assert!(st.files_to_enrich().unwrap().is_empty());
        }
    }

    #[test]
    fn req290_ac3_only_the_last_tried_list_is_kept() {
        for fresh in [false, true] {
            let (_d, mut st) = r290_store(&["a", "b"], &["a", "b"]);
            r290_rewrite(&mut st, r290_types(&["a", "b2"]), fresh);
            assert_eq!(r290_hash(&st), None);
            // Enrichissement delta réussi simulé : seuls les résumés reçus, `b2` omis.
            let kept: Vec<(String, String)> = vec![(r290_id("a"), "résumé a".into())];
            st.apply_enrichment("a.md", "h", "m", "français", &kept, &[], &[])
                .unwrap();
            assert_eq!(
                r290_hash(&st).as_deref(),
                Some(r290_expected(&format!("{}\n{}", r290_id("a"), r290_id("b2"))).as_str()),
                "fresh={fresh}"
            );
            assert!(st.files_to_enrich().unwrap().is_empty());
            r290_rewrite(&mut st, r290_types(&["a", "b2"]), fresh);
            assert!(r290_hash(&st).is_some(), "même liste, fresh={fresh}");
            assert!(st.files_to_enrich().unwrap().is_empty());
            r290_rewrite(&mut st, r290_types(&["a", "b3"]), fresh);
            assert_eq!(r290_hash(&st), None, "autre liste, fresh={fresh}");
            assert_eq!(st.files_to_enrich().unwrap().len(), 1);
        }
    }

    /// Instantané complet d'une base : toutes les lignes de toutes les tables, colonne
    /// `nodes_hash` exclue, ligne `schema_version` de `meta` exclue.
    fn r290_full_dump(db: &Connection) -> Vec<String> {
        let tables: Vec<String> = {
            let mut q = db
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
                .unwrap();
            q.query_map([], |r| r.get(0))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let mut out = Vec::new();
        for t in tables {
            let cols: Vec<String> = {
                let mut q = db
                    .prepare(&format!("SELECT name FROM pragma_table_info('{t}')"))
                    .unwrap();
                q.query_map([], |r| r.get::<_, String>(0))
                    .unwrap()
                    .map(|r| r.unwrap())
                    .filter(|c| c != "nodes_hash")
                    .collect()
            };
            let filter = if t == "meta" {
                " WHERE key <> 'schema_version'"
            } else {
                ""
            };
            let sql = format!("SELECT {} FROM {t}{filter} ORDER BY 1, 2", cols.join(", "));
            let mut q = db.prepare(&sql).unwrap();
            let n = cols.len();
            let rows: Vec<String> = q
                .query_map([], |r| {
                    let vals: Vec<rusqlite::types::Value> = (0..n)
                        .map(|i| r.get(i))
                        .collect::<std::result::Result<_, _>>(
                    )?;
                    Ok(format!("{vals:?}"))
                })
                .unwrap()
                .map(|r| r.unwrap())
                .collect();
            out.push(format!("{t}: {rows:?}"));
        }
        out
    }

    #[test]
    fn req290_ac4_migration_16_to_17_hashes_the_summary_ids() {
        let dir = tempdir().unwrap();
        let mut st = Store::open_or_create(dir.path()).unwrap();
        let sums = |ids: &[&str]| -> Vec<(String, String)> {
            ids.iter()
                .map(|i| ((*i).to_string(), "s".to_string()))
                .collect()
        };
        st.insert_pending_files(&[file("a.md"), file("b.md"), file("c.md")])
            .unwrap();
        for (path, q) in [("a.md", "x"), ("b.md", "z"), ("c.md", "w")] {
            st.replace_structure(path, &[ty(&format!("p.{q}"), path)], &[])
                .unwrap();
        }
        st.replace_structure("a.md", &[ty("p.x", "a.md"), ty("p.y", "a.md")], &[])
            .unwrap();
        st.apply_enrichment(
            "a.md",
            "h",
            "m",
            "français",
            &sums(&["type:p.y", "type:p.x"]),
            &[],
            &[],
        )
        .unwrap();
        st.apply_enrichment("b.md", "h", "m", "français", &[], &[], &[])
            .unwrap();
        st.apply_enrichment("c.md", "h", "m", "français", &[], &[], &[])
            .unwrap();
        drop(st);
        let db = Connection::open(db_path(dir.path())).unwrap();
        db.execute(
            "UPDATE enrichments SET payload = '{' WHERE path = 'c.md'",
            [],
        )
        .unwrap();
        let before = r290_full_dump(&db);
        db.execute_batch(
            "ALTER TABLE enrichments DROP COLUMN nodes_hash;
             UPDATE meta SET value = '16' WHERE key = 'schema_version';
             PRAGMA user_version = 16;",
        )
        .unwrap();
        drop(db);
        let _st = Store::open_or_create(dir.path()).unwrap();
        assert_eq!(st_user_version(dir.path()), 17);
        let db = Connection::open(db_path(dir.path())).unwrap();
        let rows: Vec<(String, String, i64, Option<String>)> = {
            let mut q = db
                .prepare("SELECT path, payload, used_at, nodes_hash FROM enrichments ORDER BY path")
                .unwrap();
            q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .unwrap()
                .map(|r| r.unwrap())
                .collect()
        };
        let empty = r290_expected("");
        assert_eq!(
            rows.iter().map(|r| r.3.clone()).collect::<Vec<_>>(),
            vec![
                Some(r290_expected("type:p.x\ntype:p.y")),
                Some(empty.clone()),
                Some(empty)
            ]
        );
        assert_eq!(r290_full_dump(&db), before);
        // Seconde ouverture : rien n'est refait.
        db.execute(
            "UPDATE enrichments SET nodes_hash = 'x' WHERE path = 'a.md'",
            [],
        )
        .unwrap();
        drop(db);
        drop(Store::open_or_create(dir.path()).unwrap());
        let db = Connection::open(db_path(dir.path())).unwrap();
        let kept: String = db
            .query_row(
                "SELECT nodes_hash FROM enrichments WHERE path = 'a.md'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(kept, "x");
    }

    #[test]
    fn req290_ac4_schema_16_read_only_keeps_todays_rule() {
        let (dir, mut st) = r290_store(&["a", "b"], &["a", "b"]);
        r290_rewrite(&mut st, r290_types(&["a", "b2"]), false);
        assert_eq!(r290_hash(&st), None);
        drop(st);
        let db = Connection::open(db_path(dir.path())).unwrap();
        db.execute_batch(
            "ALTER TABLE enrichments DROP COLUMN nodes_hash;
             UPDATE meta SET value = '16' WHERE key = 'schema_version';
             PRAGMA user_version = 16;",
        )
        .unwrap();
        drop(db);
        let ro = Store::open_readonly(dir.path()).unwrap();
        assert_eq!(ro.opened_schema_version(), 16);
        assert!(ro.files_to_enrich().unwrap().is_empty());
        assert_eq!(st_user_version(dir.path()), 16);
    }

    #[test]
    fn req290_ac5_adopted_orphan_gets_the_hash_of_the_new_nodes_and_is_not_marked() {
        for fresh in [false, true] {
            let (_d, mut st) = enriched_store();
            if fresh {
                st.reset_with_pending_files(&[file("b.md")]).unwrap();
            } else {
                st.remove_file("a.md").unwrap();
                st.insert_pending_files(&[file("b.md")]).unwrap();
            }
            st.load_orphan_enrichments().unwrap();
            let w = st
                .write_prepared(&[r290_prepared("b.md", vec![ty("p.A", "b.md")])])
                .unwrap();
            assert_eq!(w.reapplied, 1, "fresh={fresh}");
            let hash: Option<String> = st
                .conn
                .query_row(
                    "SELECT nodes_hash FROM enrichments WHERE path = 'b.md'",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(hash, Some(r290_expected("type:p.A")), "fresh={fresh}");
        }
    }
}

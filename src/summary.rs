//! Résumé global (REQ-019) : calculé sans LLM, stocké à la fin de chaque build, lu par `summary`.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::out::Out;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::model::{Edge, EdgeKind, Node, NodeKind};
use crate::store::{CommunityRow, Store};
use crate::tracked;

/// Nombre de nœuds de plus haut degré et de thèmes retenus.
const TOP: usize = 10;

/// Module du résumé : identifiant, nom court, identifiants de ses dépendances (`depends_on`).
pub(crate) struct ModuleEntry {
    pub id: String,
    pub short: String,
    pub depends_on: Vec<String>,
}

/// Résumé du graphe (modules, nœuds les plus reliés, thèmes, communautés), fonction pure de
/// quatre entrées (DEC-078, DEC-120) : les modules avec leurs dépendances, le degré des nœuds
/// reliés (au moins les dix plus hauts ; un lien d'un nœud vers lui-même compte deux fois), le
/// nombre de mentions de chaque concept mentionné, et les communautés de la passe (le total et
/// les dix premières, dans l'ordre des numéros). Les égalités sont départagées par identifiant,
/// en ordre d'octets.
pub(crate) fn compute(
    mut modules: Vec<ModuleEntry>,
    mut degrees: Vec<(String, u64)>,
    mut mentions: Vec<(String, u64)>,
    communities: &[CommunityRow],
) -> Value {
    modules.sort_by(|a, b| a.id.cmp(&b.id));
    let modules: Vec<Value> = modules
        .into_iter()
        .map(|mut m| {
            m.depends_on.sort_unstable();
            json!({"id": m.id, "name": m.short, "depends_on": m.depends_on})
        })
        .collect();

    degrees.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let top_nodes: Vec<Value> = degrees
        .iter()
        .take(TOP)
        .map(|(id, d)| json!({"id": id, "degree": d}))
        .collect();

    mentions.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let themes: Vec<Value> = mentions
        .iter()
        .take(TOP)
        .map(|(id, c)| json!({"concept": id, "mentions": c}))
        .collect();

    let top: Vec<Value> = communities
        .iter()
        .take(TOP)
        .map(|c| json!({"id": c.id, "label": c.label, "size": c.size, "cohesion": c.cohesion}))
        .collect();
    json!({
        "modules": modules,
        "top_nodes": top_nodes,
        "themes": themes,
        "communities": {"total": communities.len(), "top": top},
    })
}

/// Résumé d'une passe complète, tiré des nœuds chargés par la passe et des liens qu'elle écrit
/// (dédupliqués comme à l'écriture) : ni `nodes` ni `edges` ne sont relus.
pub(crate) fn from_pass(nodes: &[Node], edges: &[Edge], communities: &[CommunityRow]) -> Value {
    let mut seen: HashSet<(&str, &str, &str)> = HashSet::new();
    let mut deps: HashMap<&str, Vec<String>> = HashMap::new();
    let mut degree: HashMap<&str, u64> = HashMap::new();
    let mut mentions: HashMap<&str, u64> = HashMap::new();
    for e in edges {
        if !seen.insert((&e.source, &e.target, e.kind.as_str())) {
            continue;
        }
        *degree.entry(&e.source).or_default() += 1;
        *degree.entry(&e.target).or_default() += 1;
        match e.kind {
            EdgeKind::DependsOn => deps.entry(&e.source).or_default().push(e.target.clone()),
            EdgeKind::Mentions => *mentions.entry(&e.target).or_default() += 1,
            _ => {}
        }
    }
    let modules = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Module)
        .map(|n| ModuleEntry {
            id: n.id.clone(),
            short: n.short.clone(),
            depends_on: deps.remove(n.id.as_str()).unwrap_or_default(),
        })
        .collect();
    let themes = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Concept)
        .filter_map(|n| mentions.get(n.id.as_str()).map(|c| (n.id.clone(), *c)))
        .collect();
    let degrees = degree
        .into_iter()
        .map(|(i, d)| (i.to_string(), d))
        .collect();
    compute(modules, degrees, themes, communities)
}

/// Résumé d'une passe incrémentale, dans la transaction de la passe et après l'écriture des
/// liens : modules et concepts viennent des nœuds chargés par la passe ; dépendances, dix plus
/// hauts degrés et mentions sont lus par requêtes agrégées (DEC-078).
pub(crate) fn from_store(
    store: &Store,
    nodes: &[Node],
    communities: &[CommunityRow],
) -> Result<Value> {
    let mut modules = Vec::new();
    for n in nodes.iter().filter(|n| n.kind == NodeKind::Module) {
        modules.push(ModuleEntry {
            id: n.id.clone(),
            short: n.short.clone(),
            depends_on: store.module_dependencies(&n.id)?,
        });
    }
    let concepts: HashSet<&str> = nodes
        .iter()
        .filter(|n| n.kind == NodeKind::Concept)
        .map(|n| n.id.as_str())
        .collect();
    let mentions = store
        .concept_mentions()?
        .into_iter()
        .filter(|(id, _)| concepts.contains(id.as_str()))
        .collect();
    Ok(compute(
        modules,
        store.top_degrees(TOP)?,
        mentions,
        communities,
    ))
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Résumé sérialisé, avec son horodatage (millisecondes Unix).
pub(crate) fn stamped(summary: &Value) -> (String, i64) {
    (summary.to_string(), now_millis())
}

/// Résumé stocké, avec `computed_at`.
pub(crate) fn load(store: &Store) -> Result<Value> {
    let (text, at) = store.summary()?.ok_or_else(|| {
        Error::Message("aucun résumé enregistré : lancez `nephila build`".to_string())
    })?;
    let mut v: Value = serde_json::from_str(&text).map_err(|e| {
        Error::Message(format!(
            "résumé enregistré illisible ({e}) : lancez `nephila build`"
        ))
    })?;
    v["computed_at"] = json!(at);
    // Communautés non calculées (schéma 5 à 8 lu sans migration, ou clé absente d'un résumé
    // stocké avant elles) : `null`.
    if v.get("communities").is_none() || !store.communities_computed()? {
        v["communities"] = Value::Null;
    } else if let Some(top) = v["communities"]["top"].as_array_mut() {
        // Noms et descriptions de sous-système (REQ-263) : `communities` est la seule source.
        let rows = store.community_list()?;
        for e in top {
            let Some(row) = e["id"]
                .as_i64()
                .and_then(|id| rows.iter().find(|r| r.id == id))
            else {
                continue;
            };
            e["label"] = json!(row.label);
            if let Some(d) = &row.description {
                e["description"] = json!(d);
            }
        }
    }
    Ok(v)
}

/// Commande `nephila summary` : lecture seule, sans LLM ni configuration.
pub fn run(repo: &Path, as_json: bool, out: &mut Out) -> Result<()> {
    let store = Store::open_readonly(repo)?;
    tracked::warn_if_tracked(repo);
    let v = load(&store)?;
    if as_json {
        writeln!(out, "{v}")?;
        return Ok(());
    }
    let list = |key: &str| v[key].as_array().cloned().unwrap_or_default();
    let modules = list("modules");
    writeln!(out, "Modules ({})", modules.len())?;
    for m in &modules {
        let deps: Vec<&str> = m["depends_on"]
            .as_array()
            .map(|a| a.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();
        // Nom qualifié (identifiant sans le préfixe de genre) : `@acme/web`, pas `web`.
        // Suivi du nom court entre parenthèses s'il n'est pas déjà la fin du nom qualifié.
        let short = m["name"].as_str();
        let qualified = m["id"]
            .as_str()
            .map(|id| id.strip_prefix("module:").unwrap_or(id))
            .or(short)
            .unwrap_or("?");
        let name = match short {
            Some(sh) if !qualified.ends_with(sh) => format!("{qualified} ({sh})"),
            _ => qualified.to_string(),
        };
        if deps.is_empty() {
            writeln!(out, "{}", crate::escape::data(&format!("  {name}")))?;
        } else {
            let l = format!("  {name} -> {}", deps.join(", "));
            writeln!(out, "{}", crate::escape::data(&l))?;
        }
    }
    writeln!(out, "Nœuds les plus reliés")?;
    for n in list("top_nodes") {
        let l = format!(
            "  {} (degré {})",
            n["id"].as_str().unwrap_or("?"),
            n["degree"]
        );
        writeln!(out, "{}", crate::escape::data(&l))?;
    }
    writeln!(out, "Thèmes")?;
    let themes = list("themes");
    if themes.is_empty() {
        writeln!(out, "  aucun thème (graphe non enrichi)")?;
    }
    for t in themes {
        let l = format!(
            "  {} ({} mentions)",
            t["concept"].as_str().unwrap_or("?"),
            t["mentions"]
        );
        writeln!(out, "{}", crate::escape::data(&l))?;
    }
    write_communities(&v["communities"], out)
}

/// Section des communautés (REQ-148) : total et dix premières, en variante courte.
fn write_communities(c: &Value, out: &mut Out) -> Result<()> {
    let Some(top) = c["top"].as_array() else {
        writeln!(out, "Communautés")?;
        writeln!(out, "  communautés non calculées (lancez nephila update)")?;
        return Ok(());
    };
    writeln!(out, "Communautés ({})", c["total"])?;
    for e in top.iter().take(TOP) {
        let row = CommunityRow {
            id: e["id"].as_i64().unwrap_or(0),
            label: e["label"].as_str().unwrap_or("?").to_string(),
            pivot: String::new(),
            size: e["size"].as_i64().unwrap_or(0),
            cohesion: 0.0,
            description: None,
        };
        let mut l = format!("  {}", crate::query::community::community_line(&row, false));
        if let Some(d) = e["description"].as_str() {
            l.push_str(" : ");
            l.push_str(d);
        }
        writeln!(out, "{}", crate::escape::data(&l))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: i64, label: &str, description: Option<&str>) -> CommunityRow {
        CommunityRow {
            id,
            label: label.to_string(),
            pivot: String::new(),
            size: 12,
            cohesion: 0.5,
            description: description.map(String::from),
        }
    }

    #[test]
    fn req263_ac1_load_overlays_names_and_descriptions() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open_or_create(dir.path()).unwrap();
        let stored = compute(
            vec![],
            vec![],
            vec![],
            &[row(0, "pivot0", None), row(1, "pivot1", None)],
        );
        let (text, at) = stamped(&stored);
        store.set_summary(&text, at).unwrap();
        drop(store);
        let conn = rusqlite::Connection::open(dir.path().join(".nephila/graph.db")).unwrap();
        let rows = [
            row(0, "Commandes", Some("Reçoit les commandes.")),
            row(1, "pivot1", None),
        ];
        crate::store::replace_communities_tx(&conn, &rows, &[]).unwrap();
        conn.execute(
            "UPDATE communities SET label = ?1, description = ?2 WHERE id = 0",
            ["Commandes", "Reçoit les commandes."],
        )
        .unwrap();
        let store = Store::open_readonly(dir.path()).unwrap();
        let v = load(&store).unwrap();
        let top = &v["communities"]["top"];
        assert_eq!(top[0]["label"], "Commandes");
        assert_eq!(top[0]["description"], "Reçoit les commandes.");
        assert_eq!(top[1]["label"], "pivot1");
        assert!(top[1].get("description").is_none());
        // Le texte stocké n'est pas réécrit (AC-019-3).
        assert_eq!(store.summary().unwrap().unwrap().0, text);
    }
}

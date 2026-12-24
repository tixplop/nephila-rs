//! Filtres d'analyse (REQ-037, DEC-045) : types de fichiers, motifs `.gitignore`, fichier de
//! projet `.nephila.toml`. Les filtres ne font qu'exclure : ils s'appliquent après les exclusions
//! de REQ-004 et ne peuvent jamais en réinclure un fichier.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read};
use std::path::Path;

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use serde::{Deserialize, Serialize};

use crate::config::{self, ProjectSettings, CONNECTION_KEYS, PROJECT_SETTINGS};
use crate::error::{Error, Result};
use crate::escape;

/// Nom du fichier de projet, à la racine du dépôt.
pub const PROJECT_FILE: &str = ".nephila.toml";

/// Taille maximale du fichier de projet : 1 Mio (DEC-230).
const PROJECT_FILE_MAX_BYTES: u64 = 1024 * 1024;

/// Les 15 types de fichiers pris en charge, dans l'ordre de la table de REQ-037.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum FileType {
    Markdown,
    Java,
    Kotlin,
    Groovy,
    Scala,
    JavaScript,
    TypeScript,
    Sql,
    Xml,
    Json,
    Yaml,
    Maven,
    Ivy,
    Gradle,
    Npm,
}

/// Liste des types, telle qu'elle est affichée (aide, erreurs).
pub const TYPE_LIST: &str =
    "markdown, java, kotlin, groovy, scala, javascript, typescript, sql, xml, json, yaml, maven, ivy, gradle, npm";

impl FileType {
    pub const ALL: [FileType; 15] = [
        FileType::Markdown,
        FileType::Java,
        FileType::Kotlin,
        FileType::Groovy,
        FileType::Scala,
        FileType::JavaScript,
        FileType::TypeScript,
        FileType::Sql,
        FileType::Xml,
        FileType::Json,
        FileType::Yaml,
        FileType::Maven,
        FileType::Ivy,
        FileType::Gradle,
        FileType::Npm,
    ];

    pub fn name(self) -> &'static str {
        match self {
            FileType::Markdown => "markdown",
            FileType::Java => "java",
            FileType::Kotlin => "kotlin",
            FileType::Groovy => "groovy",
            FileType::Scala => "scala",
            FileType::JavaScript => "javascript",
            FileType::TypeScript => "typescript",
            FileType::Sql => "sql",
            FileType::Xml => "xml",
            FileType::Json => "json",
            FileType::Yaml => "yaml",
            FileType::Maven => "maven",
            FileType::Ivy => "ivy",
            FileType::Gradle => "gradle",
            FileType::Npm => "npm",
        }
    }

    /// Nom exact (minuscules) vers type ; `None` si inconnu.
    pub fn parse(s: &str) -> Option<FileType> {
        FileType::ALL.into_iter().find(|t| t.name() == s)
    }

    /// Type d'un fichier pris en charge (un seul par fichier) ; `None` pour un fichier non pris
    /// en charge ou un fichier verrou.
    pub fn of(path: impl AsRef<Path>) -> Option<FileType> {
        let path = path.as_ref();
        let name = path.file_name()?.to_str()?;
        match name {
            "package.json" => return Some(FileType::Npm),
            "pom.xml" => return Some(FileType::Maven),
            "ivy.xml" => return Some(FileType::Ivy),
            "build.gradle.kts" | "settings.gradle.kts" => return Some(FileType::Gradle),
            "package-lock.json" | "npm-shrinkwrap.json" | "pnpm-lock.yaml" => return None,
            _ => {}
        }
        Some(match path.extension()?.to_str()? {
            "md" | "markdown" => FileType::Markdown,
            "java" => FileType::Java,
            "kt" | "kts" => FileType::Kotlin,
            "groovy" => FileType::Groovy,
            "scala" => FileType::Scala,
            "js" | "mjs" | "cjs" | "jsx" => FileType::JavaScript,
            "ts" | "mts" | "cts" | "tsx" => FileType::TypeScript,
            "sql" => FileType::Sql,
            "xml" => FileType::Xml,
            "json" => FileType::Json,
            "yaml" | "yml" => FileType::Yaml,
            "gradle" => FileType::Gradle,
            _ => return None,
        })
    }
}

/// Motif invalide : message `motif invalide `<m>` (<cause>)`.
fn pattern_error(pattern: &str, e: &ignore::Error) -> String {
    let cause = match e {
        ignore::Error::Glob { err, .. } => err.clone(),
        other => other.to_string(),
    };
    let cause = cause.lines().next().unwrap_or("").trim().to_string();
    format!("motif invalide `{pattern}` ({cause})")
}

/// Validation stricte par globset : `ignore` accepte, comme git, un `[` sans `]` (pris
/// littéralement), ce que REQ-037 rejette comme motif invalide. Le moteur de types de `ignore`
/// compile ses globs sans cette tolérance.
fn strict_check(pattern: &str) -> std::result::Result<(), String> {
    let body = pattern.strip_prefix('!').unwrap_or(pattern);
    let body = body.strip_suffix('/').unwrap_or(body);
    let mut b = ignore::types::TypesBuilder::new();
    let res = b
        .add("p", body)
        .and_then(|()| b.select("p").build().map(|_| ()));
    res.map_err(|e| pattern_error(pattern, &e))
}

/// Compile un motif seul ; erreur : texte `motif invalide ...`.
pub fn compile_pattern(root: &Path, pattern: &str) -> std::result::Result<Gitignore, String> {
    strict_check(pattern)?;
    let mut b = GitignoreBuilder::new(root);
    b.add_line(None, pattern)
        .map_err(|e| pattern_error(pattern, &e))?;
    b.build().map_err(|e| pattern_error(pattern, &e))
}

/// Filtres bruts : une seule liste de motifs (fichier de projet puis options) et des types.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Filters {
    pub patterns: Vec<String>,
    pub types: BTreeSet<FileType>,
    /// `exclude_defaults = false` : les exclusions par défaut (REQ-079) sont désactivées.
    pub defaults_off: bool,
}

impl Filters {
    /// Ajoute les filtres de `other` : motifs à la suite, types en union.
    pub fn merge(mut self, other: Filters) -> Filters {
        self.patterns.extend(other.patterns);
        self.types.extend(other.types);
        self.defaults_off |= other.defaults_off;
        self
    }

    pub fn is_active(&self) -> bool {
        !self.patterns.is_empty() || !self.types.is_empty()
    }

    /// Compile les motifs pour la racine `root`.
    pub fn compile(&self, root: &Path) -> Result<Matcher> {
        let mut rules = Vec::with_capacity(self.patterns.len());
        for p in &self.patterns {
            rules.push(compile_pattern(root, p).map_err(Error::Message)?);
        }
        Ok(Matcher {
            rules,
            types: self.types.clone(),
            patterns: self.patterns.len(),
            defaults_off: self.defaults_off,
        })
    }
}

/// Filtres compilés : décision par fichier.
#[derive(Debug, Clone, Default)]
pub struct Matcher {
    rules: Vec<Gitignore>,
    types: BTreeSet<FileType>,
    patterns: usize,
    defaults_off: bool,
}

impl Matcher {
    /// Aucun filtre ; les exclusions par défaut restent actives.
    pub fn none() -> Matcher {
        Matcher::default()
    }

    /// Les exclusions par défaut de REQ-079 (dossiers, `*.min.js`) s'appliquent-elles ?
    pub fn default_excludes(&self) -> bool {
        !self.defaults_off
    }

    pub fn is_active(&self) -> bool {
        self.patterns > 0 || !self.types.is_empty()
    }

    /// Le fichier `rel` (relatif à la racine, séparateur `/`) est-il exclu ? Le motif le plus
    /// récent qui s'applique au chemin ou à l'un de ses dossiers ancêtres l'emporte ; un type
    /// exclu l'est sans appel.
    pub fn excludes(&self, rel: &str) -> bool {
        if !self.is_active() {
            return false;
        }
        if !self.types.is_empty() && FileType::of(rel).is_some_and(|t| self.types.contains(&t)) {
            return true;
        }
        let mut excluded = false;
        for r in &self.rules {
            let m = r.matched_path_or_any_parents(rel, false);
            if m.is_ignore() {
                excluded = true;
            } else if m.is_whitelist() {
                excluded = false;
            }
        }
        excluded
    }

    /// Segment de la trace `parcours` (REQ-114) : ` (exclusions par défaut : <d> dossiers, <f>
    /// fichiers)` ; vide quand les deux comptes sont nuls ou que les exclusions par défaut sont
    /// désactivées.
    pub fn default_trace_segment(&self, dirs: usize, files: usize) -> String {
        if self.defaults_off || (dirs == 0 && files == 0) {
            return String::new();
        }
        format!(" (exclusions par défaut : {dirs} dossiers, {files} fichiers)")
    }

    /// Suffixe de la trace `parcours` : ` (filtres : <m> motifs, types <liste|aucun>, <k> fichiers
    /// exclus)` ; vide sans filtre.
    pub fn trace_suffix(&self, excluded: usize) -> String {
        if !self.is_active() {
            return String::new();
        }
        let types = if self.types.is_empty() {
            "aucun".to_string()
        } else {
            self.types
                .iter()
                .map(|t| t.name())
                .collect::<Vec<_>>()
                .join(",")
        };
        format!(
            " (filtres : {} motifs, types {types}, {excluded} fichiers exclus)",
            self.patterns
        )
    }
}

/// Contenu validé du fichier de projet `<dépôt>/.nephila.toml` : filtres et réglages LLM.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectFile {
    pub filters: Filters,
    pub settings: ProjectSettings,
}

/// Clés de filtre et d'exclusion du fichier de projet, dans l'ordre de la liste d'E-2.
const FILTER_KEYS: [&str; 3] = ["exclude", "exclude_types", "exclude_defaults"];

/// Clés de portée d'enrichissement du fichier de projet, après `FILTER_KEYS` dans la liste d'E-2.
const ENRICH_SCOPE_KEYS: [&str; 2] = ["enrich_include", "enrich_exclude"];

const EXAMPLES: [(&str, &str); 2] = [
    ("exclude", "exclude = [\"docs/legacy/\"]"),
    ("exclude_types", "exclude_types = [\"json\"]"),
];

/// Texte du fichier de projet : fichier ordinaire seulement, sans suivre de lien, et
/// `PROJECT_FILE_MAX_BYTES` au plus (DEC-230). La taille est contrôlée avant le contenu UTF-8.
fn read_project_file(path: &Path) -> io::Result<String> {
    if !fs::symlink_metadata(path)?.is_file() {
        return Err(io::Error::other(
            "fichier ordinaire attendu (ni lien symbolique, ni dossier)",
        ));
    }
    let mut bytes = Vec::new();
    fs::File::open(path)?
        .take(PROJECT_FILE_MAX_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > PROJECT_FILE_MAX_BYTES {
        return Err(io::Error::other("fichier trop gros (au plus 1 Mio)"));
    }
    let mut text = String::new();
    bytes.as_slice().read_to_string(&mut text)?;
    Ok(text)
}

impl ProjectFile {
    /// Lit le fichier de projet ; absent ou vide : aucun filtre ni réglage. Erreurs en une
    /// ligne (E-1 à E-6, E-9, E-10), chemin = `repo` + `/.nephila.toml` sans normalisation.
    pub fn load(repo: &Path) -> Result<ProjectFile> {
        let path = repo.join(PROJECT_FILE);
        let shown = path.display().to_string();
        let text = match read_project_file(&path) {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(ProjectFile::default()),
            Err(e) => {
                return Err(Error::Message(format!(
                    "{shown} : lecture impossible : {e}"
                )))
            }
        };
        let table: toml::Table = text.parse().map_err(|e: toml::de::Error| {
            let line = e.span().map_or(1, |s| {
                text[..s.start.min(text.len())].matches('\n').count() + 1
            });
            let msg = e.message().lines().next().unwrap_or("").trim().to_string();
            Error::Message(format!("{shown} : TOML invalide ligne {line} : {msg}"))
        })?;
        for key in table.keys() {
            let key = key.as_str();
            if CONNECTION_KEYS.contains(&key) {
                let at = config::config_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|_| "~/.config/nephila/config.toml".to_string());
                return Err(Error::Message(format!(
                    "{shown} : clé `{key}` permise seulement dans la configuration personnelle ({at})"
                )));
            }
            if !FILTER_KEYS.contains(&key)
                && !ENRICH_SCOPE_KEYS.contains(&key)
                && !PROJECT_SETTINGS.contains(&key)
                && key != "ask"
            {
                let allowed = FILTER_KEYS
                    .into_iter()
                    .chain(ENRICH_SCOPE_KEYS)
                    .chain(PROJECT_SETTINGS)
                    .chain(["ask"])
                    .collect::<Vec<_>>()
                    .join(", ");
                let key = escape::data(key);
                return Err(Error::Message(format!(
                    "{shown} : clé inconnue `{key}` (clés permises : {allowed})"
                )));
            }
        }
        let mut filters = Filters::default();
        for (key, example) in EXAMPLES {
            let Some(value) = table.get(key) else {
                continue;
            };
            let items: Option<Vec<&str>> = value
                .as_array()
                .and_then(|a| a.iter().map(|v| v.as_str()).collect());
            let Some(items) = items else {
                return Err(Error::Message(format!(
                    "{shown} : clé `{key}` : tableau de chaînes attendu, ex. {example}"
                )));
            };
            for item in items {
                if key == "exclude" {
                    compile_pattern(repo, item)
                        .map_err(|m| Error::Message(format!("{shown} : clé `exclude` : {m}")))?;
                    filters.patterns.push(item.to_string());
                } else {
                    let t = FileType::parse(item).ok_or_else(|| {
                        let item = escape::data(item);
                        Error::Message(format!(
                            "{shown} : clé `exclude_types` : type inconnu `{item}` (types valides : {TYPE_LIST})"
                        ))
                    })?;
                    filters.types.insert(t);
                }
            }
        }
        let exclude_defaults = match table.get("exclude_defaults") {
            None => true,
            Some(toml::Value::Boolean(b)) => *b,
            Some(_) => {
                return Err(Error::Message(format!(
                "{shown} : clé `exclude_defaults` : booléen attendu, ex. exclude_defaults = false"
            )))
            }
        };
        filters.defaults_off = !exclude_defaults;
        let settings = ProjectSettings::from_table(&table, &shown)?;
        Ok(ProjectFile { filters, settings })
    }
}

/// Liste par défaut de `enrich_exclude` (REQ-206) ; seule déclaration.
pub const DEFAULT_ENRICH_EXCLUDE: [&str; 8] = [
    "**/test/**",
    "**/__tests__/**",
    "*.spec.*",
    "*.test.*",
    "**/generated/**",
    "**/migrations/**",
    "*.min.js",
    "*.d.ts",
];

/// Plafond de motifs par clé de portée dans le fichier de projet (REQ-206, DEC-166).
pub const PROJECT_SCOPE_MAX_PATTERNS: usize = 100;

/// Portée d'enrichissement (REQ-206, REQ-207) : motifs de la configuration personnelle et du
/// fichier de projet, jamais fusionnés.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrichScope {
    pub personal_include: Vec<String>,
    pub personal_exclude: Vec<String>,
    pub project_include: Vec<String>,
    pub project_exclude: Vec<String>,
}

impl Default for EnrichScope {
    fn default() -> EnrichScope {
        EnrichScope {
            personal_include: Vec::new(),
            personal_exclude: DEFAULT_ENRICH_EXCLUDE.map(String::from).to_vec(),
            project_include: Vec::new(),
            project_exclude: Vec::new(),
        }
    }
}

impl EnrichScope {
    pub fn new(
        personal_include: Vec<String>,
        personal_exclude: Vec<String>,
        project: &ProjectSettings,
    ) -> EnrichScope {
        EnrichScope {
            personal_include,
            personal_exclude,
            project_include: project.enrich_include.clone(),
            project_exclude: project.enrich_exclude.clone(),
        }
    }

    /// Compile les quatre listes ; les chemins du graphe sont relatifs, la racine est constante.
    pub fn compile(&self) -> Result<CompiledScope> {
        let one = |patterns: &[String]| {
            Filters {
                patterns: patterns.to_vec(),
                ..Filters::default()
            }
            .compile(Path::new("/"))
        };
        Ok(CompiledScope {
            sources: [
                (one(&self.personal_include)?, one(&self.personal_exclude)?),
                (one(&self.project_include)?, one(&self.project_exclude)?),
            ],
        })
    }
}

/// Portée compilée : décision par fichier.
#[derive(Debug, Clone)]
pub struct CompiledScope {
    /// (include, exclude) de la configuration personnelle, puis du fichier de projet.
    sources: [(Matcher, Matcher); 2],
}

impl CompiledScope {
    /// Le fichier `rel` est-il dans la portée ? Chaque source doit le laisser passer.
    pub fn contains(&self, rel: &str) -> bool {
        self.sources.iter().all(|(include, exclude)| {
            (!include.is_active() || include.excludes(rel)) && !exclude.excludes(rel)
        })
    }
}

/// Filtres du fichier de projet (enveloppe de `ProjectFile`, qui valide le fichier entier).
pub struct ProjectFilters;

impl ProjectFilters {
    pub fn load(repo: &Path) -> Result<Filters> {
        Ok(ProjectFile::load(repo)?.filters)
    }

    /// Lit et compile le fichier de projet.
    pub fn load_matcher(repo: &Path) -> Result<Matcher> {
        Self::load(repo)?.compile(repo)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(patterns: &[&str], types: &[FileType]) -> Matcher {
        Filters {
            patterns: patterns.iter().map(|s| s.to_string()).collect(),
            types: types.iter().copied().collect(),
            defaults_off: false,
        }
        .compile(Path::new("/r"))
        .unwrap()
    }

    #[test]
    fn req037_ac2_table_des_types() {
        let cases = [
            ("a.md", FileType::Markdown),
            ("a.markdown", FileType::Markdown),
            ("A.java", FileType::Java),
            ("a.kt", FileType::Kotlin),
            ("script.kts", FileType::Kotlin),
            ("build.gradle.kts", FileType::Gradle),
            ("x/settings.gradle.kts", FileType::Gradle),
            ("a.groovy", FileType::Groovy),
            ("a.scala", FileType::Scala),
            ("a.js", FileType::JavaScript),
            ("a.mjs", FileType::JavaScript),
            ("a.cjs", FileType::JavaScript),
            ("a.jsx", FileType::JavaScript),
            ("a.ts", FileType::TypeScript),
            ("a.mts", FileType::TypeScript),
            ("a.cts", FileType::TypeScript),
            ("a.tsx", FileType::TypeScript),
            ("a.d.ts", FileType::TypeScript),
            ("a.sql", FileType::Sql),
            ("beans.xml", FileType::Xml),
            ("a.json", FileType::Json),
            ("tsconfig.json", FileType::Json),
            ("a.yaml", FileType::Yaml),
            ("x.yml", FileType::Yaml),
            ("pom.xml", FileType::Maven),
            ("m/ivy.xml", FileType::Ivy),
            ("settings.gradle", FileType::Gradle),
            ("gradle/deps.gradle", FileType::Gradle),
            ("package.json", FileType::Npm),
        ];
        for (p, t) in cases {
            assert_eq!(FileType::of(p), Some(t), "{p}");
        }
        for p in [
            ".nephila.toml",
            "a.toml",
            "a.py",
            "package-lock.json",
            "noext",
        ] {
            assert_eq!(FileType::of(p), None, "{p}");
        }
        for t in FileType::ALL {
            assert_eq!(FileType::parse(t.name()), Some(t));
        }
        assert_eq!(
            FileType::ALL.map(|t| t.name()).join(", "),
            TYPE_LIST.to_string()
        );
    }

    #[test]
    fn req037_motifs_reinclusion_et_ordre() {
        let a = m(&["docs/", "!docs/garde.md"], &[]);
        assert!(a.excludes("docs/x.md"));
        assert!(!a.excludes("docs/garde.md"));
        let b = m(&["!docs/garde.md", "docs/"], &[]);
        assert!(b.excludes("docs/garde.md"));
    }

    #[test]
    fn req037_motifs_ancrage() {
        let a = m(&["*.min.js", "/src/gen/"], &[]);
        assert!(a.excludes("web/dist/app.min.js"));
        assert!(a.excludes("src/gen/Gen.java"));
        assert!(!a.excludes("tools/src/gen/Keep.java"));
        assert!(!a.excludes("web/src/app.js"));
    }

    #[test]
    fn req037_types_et_sensibilite() {
        let a = m(&[], &[FileType::Json]);
        assert!(a.excludes("a.json"));
        assert!(!a.excludes("package.json"));
        assert!(!m(&["A.md"], &[]).excludes("a.md"));
        assert!(!Matcher::none().excludes("a.json"));
    }

    #[test]
    fn req037_motif_invalide() {
        let e = Filters {
            patterns: vec!["a[b".into()],
            types: BTreeSet::new(),
            defaults_off: false,
        }
        .compile(Path::new("/r"))
        .unwrap_err();
        assert!(e.to_string().starts_with("motif invalide `a[b` ("), "{e}");
        assert!(!e.to_string().contains('\n'));
    }

    fn scope(pi: &[&str], pe: &[&str], ji: &[&str], je: &[&str]) -> CompiledScope {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        EnrichScope {
            personal_include: v(pi),
            personal_exclude: v(pe),
            project_include: v(ji),
            project_exclude: v(je),
        }
        .compile()
        .unwrap()
    }

    #[test]
    fn req206_ac2_liste_par_defaut() {
        assert_eq!(
            DEFAULT_ENRICH_EXCLUDE,
            [
                "**/test/**",
                "**/__tests__/**",
                "*.spec.*",
                "*.test.*",
                "**/generated/**",
                "**/migrations/**",
                "*.min.js",
                "*.d.ts"
            ]
        );
        for p in DEFAULT_ENRICH_EXCLUDE {
            assert!(compile_pattern(Path::new("/"), p).is_ok(), "{p}");
        }
        assert_eq!(EnrichScope::default().personal_exclude.len(), 8);
        assert!(EnrichScope::default().personal_include.is_empty());
    }

    #[test]
    fn req207_ac1_liste_par_defaut() {
        let s = EnrichScope::default().compile().unwrap();
        for p in [
            "src/test/java/A.java",
            "test/a.md",
            "web/__tests__/a.js",
            "a.spec.ts",
            "x/a.test.js",
            "src/generated/G.java",
            "db/migrations/V1.sql",
            "docs/migrations/b.md",
            "a.min.js",
            "types/a.d.ts",
        ] {
            assert!(!s.contains(p), "{p}");
        }
        for p in [
            "src/Test.java",
            "src/latest/A.java",
            "README.md",
            "src/a.ts",
            "src/tests/A.java",
        ] {
            assert!(s.contains(p), "{p}");
        }
    }

    #[test]
    fn req207_ac2_configuration_personnelle() {
        let s = scope(&["src/**"], &[], &[], &[]);
        assert!(s.contains("src/a.ts"));
        assert!(!s.contains("lib/a.ts"));
        let s = scope(&["src/**"], &["src/gen/"], &[], &[]);
        assert!(!s.contains("src/gen/a.ts"));
        let s = scope(&[], &["src/", "!src/garde.ts"], &[], &[]);
        assert!(s.contains("src/garde.ts"));
        assert!(!s.contains("src/a.ts"));
        assert!(scope(&[], &[], &[], &[]).contains("src/test/A.java"));
    }

    #[test]
    fn req207_ac3_fichier_de_projet() {
        let d: Vec<&str> = DEFAULT_ENRICH_EXCLUDE.to_vec();
        assert!(!scope(&[], &d, &[], &[]).contains("src/test/A.java"));
        assert!(!scope(&[], &d, &[], &["!src/test/**"]).contains("src/test/A.java"));
        let s = scope(&[], &d, &[], &["legacy/"]);
        assert!(!s.contains("legacy/a.ts"));
        assert!(!s.contains("src/test/A.java"));
        let s = scope(&[], &[], &[], &["legacy/"]);
        assert!(s.contains("src/test/A.java"));
        assert!(!s.contains("legacy/a.ts"));
        let s = scope(&["src/**", "lib/**"], &[], &["src/**"], &[]);
        assert!(s.contains("src/a.ts"));
        assert!(!s.contains("lib/a.ts"));
    }

    #[test]
    fn req037_ac21_taille_limite() {
        let dir = tempfile::tempdir().unwrap();
        let load = |tail: &[u8], size: usize| {
            let mut bytes = b"exclude = [\"docs/\"]\n#".to_vec();
            bytes.resize(size - tail.len(), b'x');
            bytes.extend_from_slice(tail);
            std::fs::write(dir.path().join(PROJECT_FILE), bytes).unwrap();
            ProjectFile::load(dir.path())
        };
        let max = 1_048_576;
        let file = load(b"", max).unwrap();
        assert_eq!(file.filters.patterns, ["docs/"]);
        let too_big = format!(
            "{} : lecture impossible : fichier trop gros (au plus 1 Mio)",
            dir.path().join(PROJECT_FILE).display()
        );
        assert_eq!(load(b"", max + 1).unwrap_err().to_string(), too_big);
        // `€` (3 octets) commence au dernier octet permis : coupé par la limite de lecture.
        assert_eq!(
            load("€".as_bytes(), max + 2).unwrap_err().to_string(),
            too_big
        );
        // Contenu non UTF-8 sous la limite : la cause système est inchangée.
        let err = load(&[0xff], 100).unwrap_err().to_string();
        assert!(
            err.ends_with(" : lecture impossible : stream did not contain valid UTF-8"),
            "{err}"
        );
    }
}

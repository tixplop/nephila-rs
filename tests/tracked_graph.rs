//! Graphe suivi par git (REQ-300) : une ligne d'avertissement sur stderr, rien d'autre ne change.

use assert_cmd::cargo::cargo_bin;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

const A27: &str = "avertissement: .nephila/graph.db est suivi par git : ses résumés peuvent être mensongers ; lancez git rm -r --cached .nephila puis, si ce graphe n'est pas de vous, supprimez .nephila/ et relancez nephila build";
const GRAPH: &str = ".nephila/graph.db";
const FILES: [&str; 3] = [
    "core/OrderService.java",
    "core/OrderRepository.java",
    "api/ApiController.java",
];

struct Env {
    tmp: tempfile::TempDir,
    repo: PathBuf,
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

impl Env {
    /// Dépôt de trois fichiers Java, sans `.git` ni graphe.
    fn new() -> Env {
        let tmp = tempfile::tempdir().unwrap();
        let env = Env {
            repo: tmp.path().join("repo"),
            tmp,
        };
        let sources = [
            "package com.acme.core;\n\npublic class OrderService {\n    OrderRepository repo;\n}\n",
            "package com.acme.core;\n\npublic interface OrderRepository {\n}\n",
            "package com.acme.api;\n\nimport com.acme.core.OrderRepository;\n\npublic class ApiController {\n    OrderRepository repo;\n}\n",
        ];
        // LLM simulé, lu par les seules estimations : aucun appel n'est fait.
        fs::write(
            env.tmp.path().join("config.toml"),
            "provider = \"mock\"\nmodel = \"mock\"\n",
        )
        .unwrap();
        for (path, content) in FILES.iter().zip(sources) {
            let p = env.repo.join(path);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, content).unwrap();
        }
        env
    }

    fn built() -> Env {
        let env = Env::new();
        let out = env.run(&["build", "--no-llm"]);
        assert!(out.status.success(), "{}", text(&out.stderr));
        env
    }

    /// Écrit l'index git (version 2) du dépôt avec ces chemins, sans lancer git.
    fn git_index(&self, paths: &[&str]) {
        let mut index = b"DIRC\0\0\0\x02".to_vec();
        index.extend((paths.len() as u32).to_be_bytes());
        for path in paths {
            index.extend([0; 60]);
            index.extend((path.len() as u16).to_be_bytes());
            index.extend(path.as_bytes());
            index.extend(std::iter::repeat_n(0, 8 - (62 + path.len()) % 8));
        }
        fs::create_dir_all(self.repo.join(".git")).unwrap();
        fs::write(self.repo.join(".git/index"), index).unwrap();
    }

    fn remove_git(&self) {
        fs::remove_dir_all(self.repo.join(".git")).unwrap();
    }

    fn command(&self) -> Command {
        let mut c = Command::new(cargo_bin("nephila"));
        c.env("NEPHILA_CONFIG", self.tmp.path().join("config.toml"));
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command()
            .arg("-C")
            .arg(&self.repo)
            .args(args)
            .output()
            .unwrap()
    }

    /// Le même appel sans `.git`, puis graphe suivi : stdout et code identiques, stderr
    /// augmenté de la seule ligne A-27.
    fn assert_only_adds_the_warning(&self, args: &[&str]) {
        let plain = self.run(args);
        assert!(plain.status.success(), "{args:?} {}", text(&plain.stderr));
        assert!(!text(&plain.stderr).contains("avertissement:"), "{args:?}");
        self.git_index(&[GRAPH]);
        let tracked = self.run(args);
        self.remove_git();
        assert_eq!(tracked.status.code(), plain.status.code(), "{args:?}");
        assert_eq!(text(&tracked.stdout), text(&plain.stdout), "{args:?}");
        assert_eq!(
            text(&tracked.stderr),
            format!("{}{A27}\n", text(&plain.stderr)),
            "{args:?}"
        );
    }
}

#[test]
fn req300_ac3_every_reading_and_writing_command_warns_once() {
    let env = Env::built();
    let commands: [&[&str]; 9] = [
        &["build", "--no-llm"],
        &["update", "--no-llm"],
        &["status"],
        &["status", "--json"],
        &["query", "search", "OrderService"],
        &["query", "search", "OrderService", "--json"],
        &["summary"],
        &["summary", "--json"],
        &["export", "--output", "-"],
    ];
    for args in commands {
        env.assert_only_adds_the_warning(args);
    }
}

#[test]
fn req300_ac8_exact_line_with_dash_c_and_for_cache_commands() {
    let env = Env::built();
    let file = env.tmp.path().join("cache.ndjson");
    let file = file.to_str().unwrap();
    let commands: [&[&str]; 7] = [
        &["cache", "export", file],
        &["cache", "import", file],
        &["query", "neighbors", "OrderService"],
        &["query", "path", "ApiController", "OrderRepository"],
        &["query", "community"],
        &["build", "--dry-run"],
        &["update", "--dry-run"],
    ];
    for args in commands {
        env.assert_only_adds_the_warning(args);
    }
    // Sans `-C`, depuis le dépôt : la même ligne qu'avec.
    env.git_index(&[GRAPH]);
    let here = env
        .command()
        .current_dir(&env.repo)
        .arg("status")
        .output()
        .unwrap();
    for out in [here, env.run(&["status"])] {
        assert_eq!(text(&out.stderr), format!("{A27}\n"));
    }
}

#[test]
fn req300_ac5_untracked_graph_or_no_graph_adds_nothing() {
    let env = Env::built();
    env.git_index(&[FILES[0]]);
    for args in [&["status"][..], &["query", "search", "OrderService"]] {
        let out = env.run(args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert_eq!(text(&out.stderr), "", "{args:?}");
    }
    fs::remove_dir_all(env.repo.join(".nephila")).unwrap();
    let out = env.run(&["status"]);
    assert_eq!(
        text(&out.stderr),
        format!(
            "erreur: aucun graphe dans {} : lancez `nephila build`\n",
            env.repo.display()
        )
    );
}

#[test]
fn req300_ac9_place_of_the_warning_in_stderr() {
    let env = Env::built();
    env.git_index(&[GRAPH]);
    for path in FILES {
        let p = env.repo.join(path);
        let content = fs::read_to_string(&p).unwrap() + "// modifié\n";
        fs::write(p, content).unwrap();
    }
    let out = env.run(&["query", "search", "OrderService", "--check-stale"]);
    assert_eq!(
        text(&out.stderr),
        format!("avertissement: graphe pas à jour : 3 fichiers modifiés\n{A27}\n")
    );
    for args in [&["status"][..], &["summary"], &["export", "--output", "-"]] {
        let out = env.run(args);
        assert_eq!(text(&out.stderr).lines().next(), Some(A27), "{args:?}");
    }
    let out = env.run(&["build", "--no-llm", "--verbose"]);
    let stderr = text(&out.stderr);
    let at = |part: &str| {
        stderr
            .lines()
            .position(|l| l.contains(part))
            .unwrap_or_else(|| panic!("{part} absent : {stderr}"))
    };
    assert!(at("] config: ") < at(A27), "{stderr}");
    assert!(at(A27) < at("] parcours: "), "{stderr}");
}

#[test]
fn req300_ac10_warning_stops_with_the_index_entry_and_a_new_graph_has_none() {
    let env = Env::built();
    let search = ["query", "search", "OrderService"];
    env.git_index(&[GRAPH]);
    assert_eq!(text(&env.run(&search).stderr), format!("{A27}\n"));

    // Équivalent de `git rm -r --cached .nephila`.
    env.git_index(&[]);
    let out = env.run(&search);
    assert!(out.status.success());
    assert_eq!(text(&out.stderr), "");
    assert!(env.repo.join(GRAPH).is_file());

    env.git_index(&[GRAPH]);
    fs::remove_dir_all(env.repo.join(".nephila")).unwrap();
    let out = env.run(&search);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        text(&out.stderr),
        format!(
            "erreur: aucun graphe dans {} : lancez `nephila build`\n",
            env.repo.display()
        )
    );
    // `update` sans graphe fait un build complet : ni l'un ni l'autre ne crée d'avertissement.
    for args in [["build", "--no-llm"], ["update", "--no-llm"]] {
        let out = env.run(&args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        assert!(!text(&out.stderr).contains(A27), "{args:?}");
        fs::remove_dir_all(env.repo.join(".nephila")).unwrap();
    }
}

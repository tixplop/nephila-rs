//! Avertissement quand git suit `.nephila/graph.db` (REQ-300, DEC-234) : l'index git est lu,
//! git n'est pas lancé. Tout échec de lecture vaut « non suivi ».

use std::fs;
use std::path::Path;

use crate::error;

/// Écrit A-27 (design.md V-006) si git suit le graphe du dépôt.
pub(crate) fn warn_if_tracked(repo: &Path) {
    if is_tracked(repo) {
        error::warn(
            "\
.nephila/graph.db est suivi par git : ses résumés peuvent être mensongers ; \
lancez git rm -r --cached .nephila puis, si ce graphe n'est pas de vous, \
supprimez .nephila/ et relancez nephila build",
        );
    }
}

/// Vrai si l'index du premier dépôt git qui contient `repo` liste son `.nephila/graph.db`.
fn is_tracked(repo: &Path) -> bool {
    listed_in_git_index(repo).unwrap_or(false)
}

fn listed_in_git_index(repo: &Path) -> Option<bool> {
    let real = repo.canonicalize().ok()?;
    let (root, git) = real
        .ancestors()
        .map(|dir| (dir, dir.join(".git")))
        .find(|(_, git)| git.exists())?;
    let git_dir = if git.is_dir() {
        git
    } else {
        // Arbre de travail lié : chemin absolu, ou relatif au dossier du fichier `.git`.
        let link = String::from_utf8(read_regular(&git)?).ok()?;
        root.join(
            link.strip_prefix("gitdir: ")?
                .trim_end_matches(['\r', '\n']),
        )
    };
    let mut name = Vec::new();
    for part in real.strip_prefix(root).ok()?.components() {
        name.extend_from_slice(part.as_os_str().as_encoded_bytes());
        name.push(b'/');
    }
    name.extend_from_slice(b".nephila/graph.db");
    Some(lists(&read_regular(&git_dir.join("index"))?, &name))
}

/// Contenu d'un fichier ordinaire seulement : un tube ou un périphérique bloquerait la lecture.
fn read_regular(path: &Path) -> Option<Vec<u8>> {
    if !fs::metadata(path).ok()?.is_file() {
        return None;
    }
    fs::read(path).ok()
}

/// Vrai si `index` contient l'entrée `name` : le nom, suivi d'un octet nul et précédé de deux
/// octets dont les 12 bits bas sont sa longueur (4 095 veut dire « 4 095 ou plus »).
fn lists(index: &[u8], name: &[u8]) -> bool {
    let len = name.len().min(0xFFF) as u16;
    index.windows(name.len() + 3).any(|w| {
        u16::from_be_bytes([w[0], w[1]]) & 0x0FFF == len && w[2..].strip_suffix(&[0]) == Some(name)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const GRAPH: &str = ".nephila/graph.db";

    /// Index git de version 2 : en-tête, puis par chemin 62 octets (dont la longueur du nom dans
    /// les deux derniers), le nom et 1 à 8 octets nuls.
    fn git_index(paths: &[&str]) -> Vec<u8> {
        let mut index = b"DIRC\0\0\0\x02".to_vec();
        index.extend((paths.len() as u32).to_be_bytes());
        for path in paths {
            index.extend([0; 60]);
            index.extend((path.len().min(0xFFF) as u16).to_be_bytes());
            index.extend(path.as_bytes());
            index.extend(std::iter::repeat_n(0, 8 - (62 + path.len()) % 8));
        }
        index
    }

    fn write(path: &Path, content: &[u8]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn req300_ac4_tracked_at_root_in_subfolder_and_in_linked_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        write(&root.join(".git/index"), &git_index(&["a.txt", GRAPH]));
        assert!(is_tracked(&root));

        let top = tmp.path().join("top");
        write(
            &top.join(".git/index"),
            &git_index(&["a/b/.nephila/graph.db"]),
        );
        fs::create_dir_all(top.join("a/b")).unwrap();
        assert!(is_tracked(&top.join("a/b")));

        let git_dir = tmp.path().join("main/.git/worktrees/wt");
        write(&git_dir.join("index"), &git_index(&[GRAPH]));
        for (i, link) in [
            git_dir.display().to_string(),
            "../main/.git/worktrees/wt".to_string(),
        ]
        .iter()
        .enumerate()
        {
            let worktree = tmp.path().join(format!("wt{i}"));
            write(
                &worktree.join(".git"),
                format!("gitdir: {link}\n").as_bytes(),
            );
            assert!(is_tracked(&worktree), "{link}");
        }
    }

    #[test]
    fn req300_ac4_not_tracked() {
        let tmp = tempfile::tempdir().unwrap();
        // `TMPDIR` peut être dans un dépôt git : son index ne liste pas ce dossier.
        assert!(!is_tracked(tmp.path()), "pas de .git");
        assert!(!is_tracked(&tmp.path().join("absent")), "dépôt absent");

        let repo = tmp.path().join("repo");
        fs::create_dir_all(repo.join(".git")).unwrap();
        assert!(!is_tracked(&repo), "index absent");
        fs::create_dir(repo.join(".git/index")).unwrap();
        assert!(!is_tracked(&repo), "index illisible");
        fs::remove_dir(repo.join(".git/index")).unwrap();

        let full = git_index(&[GRAPH]);
        let cases: [(&str, Vec<u8>); 6] = [
            ("fichier non ajouté", git_index(&["a.txt"])),
            ("autre dossier", git_index(&["autre/.nephila/graph.db"])),
            ("fichier .bak", git_index(&[".nephila/graph.db.bak"])),
            ("index vide", Vec::new()),
            ("index tronqué", full[..full.len() - 12].to_vec()),
            ("index illisible", vec![0xFF; 200]),
        ];
        for (case, index) in cases {
            write(&repo.join(".git/index"), &index);
            assert!(!is_tracked(&repo), "{case}");
        }

        let worktree = tmp.path().join("wt");
        for link in ["n'importe quoi", "gitdir: /absent"] {
            write(&worktree.join(".git"), link.as_bytes());
            assert!(!is_tracked(&worktree), "{link}");
        }
    }

    /// Le champ de longueur plafonne à 4 095 : un nom plus long est trouvé quand même.
    #[test]
    fn req300_ac4_name_longer_than_the_length_field() {
        let long = "d/".repeat(2100) + GRAPH;
        assert!(lists(&git_index(&[&long]), long.as_bytes()));
    }
}

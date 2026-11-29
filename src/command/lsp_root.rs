//! Per-document LSP root resolution.
//!
//! Root markers are searched from the document's parent directory upward, but
//! never past the editor workspace root. Like Helix, the topmost (last found)
//! matching directory inside that boundary wins.

use std::path::{Component, Path, PathBuf};

/// Resolve the LSP root for `document_path` within `workspace_root`.
///
/// `root_markers` are literal file or directory names relative to each
/// ancestor. When no marker matches, or when the document is outside the
/// workspace, the normalized workspace root is returned.
pub fn resolve_lsp_root<S: AsRef<str>>(
    document_path: &Path,
    workspace_root: &Path,
    root_markers: &[S],
) -> PathBuf {
    let workspace_root = normalize_path(workspace_root);
    let document_dir = normalize_path(document_path.parent().unwrap_or(document_path));

    if !document_dir.starts_with(&workspace_root) {
        return workspace_root;
    }

    let mut current = document_dir;
    let mut resolved = None;

    loop {
        let contains_marker = root_markers.iter().any(|marker| {
            let marker = marker.as_ref();
            !marker.is_empty() && current.join(marker).exists()
        });
        if contains_marker {
            // Keep walking so the last match is the topmost one, matching
            // Helix's root-selection behavior.
            resolved = Some(current.clone());
        }

        if current == workspace_root {
            break;
        }
        let Some(parent) = current.parent() else {
            break;
        };
        if !parent.starts_with(&workspace_root) {
            break;
        }
        current = parent.to_path_buf();
    }

    resolved.unwrap_or(workspace_root)
}

fn normalize_path(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    std::fs::canonicalize(&absolute).unwrap_or_else(|_| normalize_lexically(&absolute))
}

fn normalize_lexically(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::Prefix(prefix) => normalized.push(prefix.as_os_str()),
            Component::RootDir => normalized.push(component.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                let _ = normalized.pop();
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::tempdir;

    fn create_document(path: &Path) {
        fs::create_dir_all(path.parent().expect("document parent")).unwrap();
        fs::write(path, "").unwrap();
    }

    #[test]
    fn no_marker_falls_back_to_workspace_root() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let document = workspace.join("packages/app/src/main.ts");
        create_document(&document);

        let root = resolve_lsp_root(&document, &workspace, &["package.json", "tsconfig.json"]);

        assert_eq!(root, fs::canonicalize(workspace).unwrap());
    }

    #[test]
    fn nearest_marker_is_used_when_it_is_the_only_match() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let package = workspace.join("packages/app");
        let document = package.join("src/main.ts");
        create_document(&document);
        fs::write(package.join("tsconfig.json"), "{}").unwrap();

        let root = resolve_lsp_root(&document, &workspace, &["package.json", "tsconfig.json"]);

        assert_eq!(root, fs::canonicalize(package).unwrap());
    }

    #[test]
    fn topmost_matching_marker_wins() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let package = workspace.join("packages/app");
        let document = package.join("src/main.tsx");
        create_document(&document);
        fs::write(package.join("tsconfig.json"), "{}").unwrap();
        fs::write(workspace.join("package.json"), "{}").unwrap();

        let root = resolve_lsp_root(&document, &workspace, &["package.json", "tsconfig.json"]);

        assert_eq!(root, fs::canonicalize(workspace).unwrap());
    }

    #[test]
    fn search_never_escapes_workspace_boundary() {
        let temp = tempdir().unwrap();
        let outer = temp.path();
        let workspace = outer.join("workspace");
        let document = workspace.join("src/Main.java");
        create_document(&document);
        fs::write(outer.join("pom.xml"), "<project />").unwrap();

        let root = resolve_lsp_root(&document, &workspace, &["pom.xml"]);

        assert_eq!(root, fs::canonicalize(workspace).unwrap());
    }

    #[test]
    fn document_outside_workspace_falls_back_to_workspace() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let outside = temp.path().join("outside");
        let document = outside.join("Main.java");
        fs::create_dir_all(&workspace).unwrap();
        create_document(&document);
        fs::write(outside.join("pom.xml"), "<project />").unwrap();

        let root = resolve_lsp_root(&document, &workspace, &["pom.xml"]);

        assert_eq!(root, fs::canonicalize(workspace).unwrap());
    }

    #[test]
    fn accepts_owned_marker_strings_and_directory_markers() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let document = workspace.join("src/main.js");
        create_document(&document);
        fs::create_dir(workspace.join(".project-root")).unwrap();
        let markers = vec![".project-root".to_string()];

        let root = resolve_lsp_root(&document, &workspace, &markers);

        assert_eq!(root, fs::canonicalize(workspace).unwrap());
    }

    #[test]
    fn normalizes_dot_and_parent_components_before_boundary_check() {
        let temp = tempdir().unwrap();
        let workspace = temp.path().join("workspace");
        let package = workspace.join("package");
        let document = package.join("src/../src/main.ts");
        create_document(&package.join("src/main.ts"));
        fs::write(package.join("tsconfig.json"), "{}").unwrap();

        let root = resolve_lsp_root(&document, &workspace, &["tsconfig.json"]);

        assert_eq!(root, fs::canonicalize(package).unwrap());
    }
}

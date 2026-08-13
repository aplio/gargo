use tree_sitter::Language;
use tree_sitter_language::LanguageFn;

use crate::syntax::indent;

const MARKDOWN_TAGS_QUERY: &str = r#"
(atx_heading
  (inline) @name) @definition.section

(setext_heading
  (paragraph) @name) @definition.section
"#;

pub struct LanguageDef {
    /// Stable, machine-readable language identifier used by Gargo's language
    /// configuration and LSP routing. Unlike `name`, this is not UI text.
    pub id: &'static str,
    /// Human-readable language name shown in the editor UI.
    pub name: &'static str,
    /// Language identifier sent in LSP `TextDocumentItem.languageId`.
    pub lsp_language_id: &'static str,
    /// Marker names used to resolve a per-document LSP workspace root.
    pub lsp_root_markers: &'static [&'static str],
    pub language_fn: LanguageFn,
    pub highlight_query: &'static str,
    pub indent_query: Option<&'static str>,
    pub tags_query: Option<&'static str>,
    pub extensions: &'static [&'static str],
}

pub struct LanguageRegistry {
    languages: Vec<LanguageDef>,
}

impl Default for LanguageRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl LanguageRegistry {
    pub fn new() -> Self {
        let languages = vec![
            LanguageDef {
                id: "rust",
                name: "Rust",
                lsp_language_id: "rust",
                lsp_root_markers: &["Cargo.toml", "Cargo.lock"],
                language_fn: tree_sitter_rust::LANGUAGE,
                highlight_query: tree_sitter_rust::HIGHLIGHTS_QUERY,
                indent_query: Some(indent::RUST_INDENT_QUERY),
                tags_query: Some(tree_sitter_rust::TAGS_QUERY),
                extensions: &["rs"],
            },
            LanguageDef {
                id: "javascript",
                name: "JavaScript",
                lsp_language_id: "javascript",
                lsp_root_markers: &["package.json", "jsconfig.json"],
                language_fn: tree_sitter_javascript::LANGUAGE,
                highlight_query: tree_sitter_javascript::HIGHLIGHT_QUERY,
                indent_query: Some(indent::JAVASCRIPT_INDENT_QUERY),
                tags_query: Some(tree_sitter_javascript::TAGS_QUERY),
                extensions: &["js", "mjs", "cjs"],
            },
            LanguageDef {
                id: "jsx",
                name: "JSX",
                lsp_language_id: "javascriptreact",
                lsp_root_markers: &["package.json", "jsconfig.json"],
                language_fn: tree_sitter_javascript::LANGUAGE,
                highlight_query: tree_sitter_javascript::HIGHLIGHT_QUERY,
                indent_query: Some(indent::JAVASCRIPT_INDENT_QUERY),
                tags_query: Some(tree_sitter_javascript::TAGS_QUERY),
                extensions: &["jsx"],
            },
            LanguageDef {
                id: "typescript",
                name: "TypeScript",
                lsp_language_id: "typescript",
                lsp_root_markers: &["package.json", "tsconfig.json"],
                language_fn: tree_sitter_typescript::LANGUAGE_TYPESCRIPT,
                highlight_query: tree_sitter_typescript::HIGHLIGHTS_QUERY,
                indent_query: Some(indent::TYPESCRIPT_INDENT_QUERY),
                tags_query: Some(tree_sitter_typescript::TAGS_QUERY),
                extensions: &["ts", "mts", "cts"],
            },
            LanguageDef {
                id: "tsx",
                name: "TSX",
                lsp_language_id: "typescriptreact",
                lsp_root_markers: &["package.json", "tsconfig.json"],
                language_fn: tree_sitter_typescript::LANGUAGE_TSX,
                highlight_query: tree_sitter_typescript::HIGHLIGHTS_QUERY,
                indent_query: Some(indent::TYPESCRIPT_INDENT_QUERY),
                tags_query: Some(tree_sitter_typescript::TAGS_QUERY),
                extensions: &["tsx"],
            },
            LanguageDef {
                id: "python",
                name: "Python",
                lsp_language_id: "python",
                lsp_root_markers: &[],
                language_fn: tree_sitter_python::LANGUAGE,
                highlight_query: tree_sitter_python::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: Some(tree_sitter_python::TAGS_QUERY),
                extensions: &["py", "pyi"],
            },
            LanguageDef {
                id: "go",
                name: "Go",
                lsp_language_id: "go",
                lsp_root_markers: &[],
                language_fn: tree_sitter_go::LANGUAGE,
                highlight_query: tree_sitter_go::HIGHLIGHTS_QUERY,
                indent_query: Some(indent::GO_INDENT_QUERY),
                tags_query: Some(tree_sitter_go::TAGS_QUERY),
                extensions: &["go"],
            },
            LanguageDef {
                id: "c",
                name: "C",
                lsp_language_id: "c",
                lsp_root_markers: &[],
                language_fn: tree_sitter_c::LANGUAGE,
                highlight_query: tree_sitter_c::HIGHLIGHT_QUERY,
                indent_query: Some(indent::C_INDENT_QUERY),
                tags_query: Some(tree_sitter_c::TAGS_QUERY),
                extensions: &["c", "h"],
            },
            LanguageDef {
                id: "json",
                name: "JSON",
                lsp_language_id: "json",
                lsp_root_markers: &[],
                language_fn: tree_sitter_json::LANGUAGE,
                highlight_query: tree_sitter_json::HIGHLIGHTS_QUERY,
                indent_query: Some(indent::JSON_INDENT_QUERY),
                tags_query: None,
                extensions: &["json"],
            },
            LanguageDef {
                id: "toml",
                name: "TOML",
                lsp_language_id: "toml",
                lsp_root_markers: &[],
                language_fn: tree_sitter_toml_ng::LANGUAGE,
                highlight_query: tree_sitter_toml_ng::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: None,
                extensions: &["toml"],
            },
            LanguageDef {
                id: "diff",
                name: "Diff",
                lsp_language_id: "diff",
                lsp_root_markers: &[],
                language_fn: tree_sitter_diff::LANGUAGE,
                highlight_query: tree_sitter_diff::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: None,
                extensions: &["diff", "patch"],
            },
            LanguageDef {
                id: "java",
                name: "Java",
                lsp_language_id: "java",
                lsp_root_markers: &["pom.xml", "build.gradle", "build.gradle.kts"],
                language_fn: tree_sitter_java::LANGUAGE,
                highlight_query: tree_sitter_java::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: Some(tree_sitter_java::TAGS_QUERY),
                extensions: &["java", "jav", "pde"],
            },
            LanguageDef {
                id: "php",
                name: "PHP",
                lsp_language_id: "php",
                lsp_root_markers: &[],
                language_fn: tree_sitter_php::LANGUAGE_PHP,
                highlight_query: tree_sitter_php::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: Some(tree_sitter_php::TAGS_QUERY),
                extensions: &["php", "phtml"],
            },
            LanguageDef {
                id: "html",
                name: "HTML",
                lsp_language_id: "html",
                lsp_root_markers: &[],
                language_fn: tree_sitter_html::LANGUAGE,
                highlight_query: tree_sitter_html::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: None,
                extensions: &["html", "htm"],
            },
            LanguageDef {
                id: "markdown",
                name: "Markdown",
                lsp_language_id: "markdown",
                lsp_root_markers: &[],
                language_fn: tree_sitter_md::LANGUAGE,
                highlight_query: tree_sitter_md::HIGHLIGHT_QUERY_BLOCK,
                indent_query: None,
                tags_query: Some(MARKDOWN_TAGS_QUERY),
                extensions: &["md", "markdown"],
            },
            LanguageDef {
                id: "yaml",
                name: "YAML",
                lsp_language_id: "yaml",
                lsp_root_markers: &[],
                language_fn: tree_sitter_yaml::LANGUAGE,
                highlight_query: tree_sitter_yaml::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: None,
                extensions: &["yml", "yaml"],
            },
            LanguageDef {
                id: "xml",
                name: "XML",
                lsp_language_id: "xml",
                lsp_root_markers: &[],
                language_fn: tree_sitter_xml::LANGUAGE_XML,
                highlight_query: tree_sitter_xml::XML_HIGHLIGHT_QUERY,
                indent_query: None,
                tags_query: None,
                extensions: &["xml", "svg", "xhtml", "xsd", "xsl"],
            },
            LanguageDef {
                id: "css",
                name: "CSS",
                lsp_language_id: "css",
                lsp_root_markers: &[],
                language_fn: tree_sitter_css::LANGUAGE,
                highlight_query: tree_sitter_css::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: None,
                extensions: &["css"],
            },
            LanguageDef {
                id: "bash",
                name: "Bash",
                lsp_language_id: "bash",
                lsp_root_markers: &[],
                language_fn: tree_sitter_bash::LANGUAGE,
                highlight_query: tree_sitter_bash::HIGHLIGHT_QUERY,
                indent_query: None,
                tags_query: None,
                extensions: &["sh", "bash", "zsh"],
            },
            LanguageDef {
                id: "cpp",
                name: "C++",
                lsp_language_id: "cpp",
                lsp_root_markers: &[],
                language_fn: tree_sitter_cpp::LANGUAGE,
                highlight_query: tree_sitter_cpp::HIGHLIGHT_QUERY,
                indent_query: None,
                tags_query: Some(tree_sitter_cpp::TAGS_QUERY),
                extensions: &["cpp", "cc", "cxx", "hpp", "hh", "hxx"],
            },
            LanguageDef {
                id: "ruby",
                name: "Ruby",
                lsp_language_id: "ruby",
                lsp_root_markers: &[],
                language_fn: tree_sitter_ruby::LANGUAGE,
                highlight_query: tree_sitter_ruby::HIGHLIGHTS_QUERY,
                indent_query: None,
                tags_query: Some(tree_sitter_ruby::TAGS_QUERY),
                extensions: &["rb"],
            },
        ];
        Self { languages }
    }

    pub fn detect_by_extension(&self, path: &str) -> Option<&LanguageDef> {
        let ext = path.rsplit('.').next()?;
        self.languages
            .iter()
            .find(|lang| lang.extensions.contains(&ext))
    }

    pub fn ts_language(lang_fn: LanguageFn) -> Language {
        Language::new(lang_fn)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detect_rust() {
        let reg = LanguageRegistry::new();
        let lang = reg.detect_by_extension("src/main.rs").unwrap();
        assert_eq!(lang.name, "Rust");
    }

    #[test]
    fn detect_typescript() {
        let reg = LanguageRegistry::new();
        let lang = reg.detect_by_extension("app.tsx").unwrap();
        assert_eq!(lang.name, "TSX");
        assert_eq!(lang.id, "tsx");
        assert_eq!(lang.lsp_language_id, "typescriptreact");
        assert_eq!(lang.lsp_root_markers, &["package.json", "tsconfig.json"]);
        let lang = reg.detect_by_extension("index.ts").unwrap();
        assert_eq!(lang.name, "TypeScript");
        assert_eq!(lang.id, "typescript");
        assert_eq!(lang.lsp_language_id, "typescript");
        assert_eq!(lang.lsp_root_markers, &["package.json", "tsconfig.json"]);
    }

    #[test]
    fn detect_unknown() {
        let reg = LanguageRegistry::new();
        assert!(reg.detect_by_extension("README.txt").is_none());
    }

    #[test]
    fn detect_toml() {
        let reg = LanguageRegistry::new();
        let lang = reg.detect_by_extension("Cargo.toml").unwrap();
        assert_eq!(lang.name, "TOML");
    }

    #[test]
    fn detect_java() {
        let reg = LanguageRegistry::new();
        let lang = reg.detect_by_extension("Main.java").unwrap();
        assert_eq!(lang.name, "Java");
        assert_eq!(lang.id, "java");
        assert_eq!(lang.lsp_language_id, "java");
        assert_eq!(
            lang.lsp_root_markers,
            &["pom.xml", "build.gradle", "build.gradle.kts"]
        );
        assert_eq!(reg.detect_by_extension("Sketch.pde").unwrap().id, "java");
    }

    #[test]
    fn detect_php() {
        let reg = LanguageRegistry::new();
        let lang = reg.detect_by_extension("index.php").unwrap();
        assert_eq!(lang.name, "PHP");
        let lang = reg.detect_by_extension("page.phtml").unwrap();
        assert_eq!(lang.name, "PHP");
    }

    #[test]
    fn detect_html() {
        let reg = LanguageRegistry::new();
        let lang = reg.detect_by_extension("index.html").unwrap();
        assert_eq!(lang.name, "HTML");
        let lang = reg.detect_by_extension("page.htm").unwrap();
        assert_eq!(lang.name, "HTML");
    }

    #[test]
    fn detect_javascript() {
        let reg = LanguageRegistry::new();
        let lang = reg.detect_by_extension("app.js").unwrap();
        assert_eq!(lang.name, "JavaScript");
        assert_eq!(lang.id, "javascript");
        assert_eq!(lang.lsp_language_id, "javascript");
        assert_eq!(lang.lsp_root_markers, &["package.json", "jsconfig.json"]);

        let jsx = reg.detect_by_extension("component.jsx").unwrap();
        assert_eq!(jsx.name, "JSX");
        assert_eq!(jsx.id, "jsx");
        assert_eq!(jsx.lsp_language_id, "javascriptreact");
        assert_eq!(jsx.lsp_root_markers, &["package.json", "jsconfig.json"]);
        assert_eq!(
            LanguageRegistry::ts_language(lang.language_fn),
            LanguageRegistry::ts_language(jsx.language_fn),
            "JavaScript and JSX must share the JavaScript grammar"
        );
    }

    #[test]
    fn language_ids_are_unique_and_stable() {
        let reg = LanguageRegistry::new();
        let mut seen = std::collections::HashSet::new();
        for language in &reg.languages {
            assert!(!language.id.is_empty());
            assert!(
                seen.insert(language.id),
                "duplicate language id: {}",
                language.id
            );
        }
    }

    #[test]
    fn detect_diff() {
        let reg = LanguageRegistry::new();
        let lang = reg.detect_by_extension("changes.diff").unwrap();
        assert_eq!(lang.name, "Diff");
        let lang = reg.detect_by_extension("changes.patch").unwrap();
        assert_eq!(lang.name, "Diff");
    }

    #[test]
    fn detect_yaml() {
        let reg = LanguageRegistry::new();
        assert_eq!(reg.detect_by_extension("config.yml").unwrap().name, "YAML");
        assert_eq!(reg.detect_by_extension("ci.yaml").unwrap().name, "YAML");
    }

    #[test]
    fn detect_xml() {
        let reg = LanguageRegistry::new();
        assert_eq!(reg.detect_by_extension("pom.xml").unwrap().name, "XML");
        assert_eq!(reg.detect_by_extension("icon.svg").unwrap().name, "XML");
    }

    #[test]
    fn detect_css() {
        let reg = LanguageRegistry::new();
        assert_eq!(reg.detect_by_extension("style.css").unwrap().name, "CSS");
    }

    #[test]
    fn detect_bash() {
        let reg = LanguageRegistry::new();
        assert_eq!(reg.detect_by_extension("install.sh").unwrap().name, "Bash");
        assert_eq!(reg.detect_by_extension("setup.bash").unwrap().name, "Bash");
    }

    #[test]
    fn detect_cpp() {
        let reg = LanguageRegistry::new();
        assert_eq!(reg.detect_by_extension("main.cpp").unwrap().name, "C++");
        assert_eq!(reg.detect_by_extension("util.hpp").unwrap().name, "C++");
    }

    #[test]
    fn detect_ruby() {
        let reg = LanguageRegistry::new();
        assert_eq!(reg.detect_by_extension("app.rb").unwrap().name, "Ruby");
    }
}

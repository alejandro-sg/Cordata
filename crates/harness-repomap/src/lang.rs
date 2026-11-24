//! Languages beyond the built-in six: a [`LanguagePlugin`] gives a tree-sitter grammar and its tags query, and
//! [`crate::RepoMap::with_language`] registers it (harness RFC M8b). A plugin is consulted before the built-ins, so it
//! can also take over an extension.

use std::sync::Arc;

use tree_sitter::{Language, Query};

pub trait LanguagePlugin: Send + Sync {
    /// Shown in diagnostics.
    fn name(&self) -> &str;
    /// File extensions it handles, without the dot.
    fn extensions(&self) -> &[&str];
    fn language(&self) -> Language;
    /// A tree-sitter tags query (`@definition.*` with `@name`, as the grammars ship them).
    fn tags_query(&self) -> String;
    /// A line that starts the file's test code (Rust's `#[cfg(test)]`), when the language has one.
    fn test_marker(&self) -> Option<&str> {
        None
    }
}

/// A registered plugin with its query compiled once.
pub(crate) struct Registered {
    pub(crate) plugin: Box<dyn LanguagePlugin>,
    pub(crate) query: Option<Query>,
}

impl Registered {
    /// `Err` names the plugin and why its query did not compile: a broken plugin is refused, never registered to map
    /// its files with no definitions (and so silently take over an extension).
    pub(crate) fn new(plugin: impl LanguagePlugin + 'static) -> Result<Arc<Self>, String> {
        let query = Query::new(&plugin.language(), &plugin.tags_query()).map_err(|e| format!("language plugin {}: tags query does not compile: {e}", plugin.name()))?;
        Ok(Arc::new(Self { plugin: Box::new(plugin), query: Some(query) }))
    }

    pub(crate) fn handles(&self, ext: &str) -> bool {
        self.plugin.extensions().contains(&ext)
    }
}

/// Which grammar parses a file.
#[derive(Clone)]
pub(crate) enum Grammar {
    Builtin(crate::Lang),
    Plugin(Arc<Registered>),
}

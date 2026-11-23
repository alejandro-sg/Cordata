//! Repo-map quality on the synthetic project, embedder off: MRR and answer coverage at a fixed budget.

use std::path::Path;

use cordata_repomap::RepoMap;

use crate::fixtures::key_facts;

/// How far down the ranking an answer is looked for; a miss counts as rank `SEARCH_LIMIT + 1`.
const SEARCH_LIMIT: usize = 500;

/// A question, the definition that answers it, and its file.
pub type Question = (&'static str, &'static str, &'static str);

/// The rank (1-based) of each question's answer, in `set` order.
pub fn ranks(map: &RepoMap, set: &[Question]) -> Vec<usize> {
    set.iter()
        .map(|(q, def, file)| {
            map.search(q, &[], SEARCH_LIMIT)
                .iter()
                .position(|h| h.def.name == *def && h.path.to_string_lossy() == *file)
                .map_or(SEARCH_LIMIT + 1, |p| p + 1)
        })
        .collect()
}

pub fn mrr(ranks: &[usize]) -> f64 {
    if ranks.is_empty() {
        return 0.0;
    }
    ranks.iter().map(|r| 1.0 / *r as f64).sum::<f64>() / ranks.len() as f64
}

/// Share of the key facts of every question in `set` that appear in a map rendered at `budget_tokens`.
pub fn coverage(map: &RepoMap, set: &[Question], budget_tokens: usize) -> f64 {
    let (mut found, mut total) = (0usize, 0usize);
    for (q, answer, _) in set {
        let rendered = map.render(q, &[], budget_tokens);
        for fact in key_facts(answer) {
            total += 1;
            found += usize::from(rendered.contains(&format!("fn {fact}(")));
        }
    }
    if total == 0 { 0.0 } else { found as f64 / total as f64 }
}

/// A map of `root` with no embedder (the hermetic setting).
pub fn map(root: &Path) -> RepoMap {
    let mut map = RepoMap::new(root);
    map.refresh();
    map
}

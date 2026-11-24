//! A ranked map of a repository's definitions, cut to a token budget: what an agent needs to know *where* things are
//! before it reads anything. Instead of grepping and opening whole files, the model gets the signatures that matter
//! most for the question, a line each, with their line numbers.
//!
//! How: tree-sitter's own `tags` queries find the definitions (Rust, Python, TypeScript/JavaScript, Go); every
//! identifier a file uses is a reference. Files form a graph — an edge from the file that uses a name to the file that
//! defines it — ranked by PageRank personalised towards the question's terms and the files it names, then each
//! definition takes its share of that rank, boosted by how well its name and signature match the question (BM25).
//!
//! Offline, deterministic, no model. A [`RepoMap`] keeps what it parsed and re-reads only files whose size or mtime
//! changed, so a refresh of an unchanged tree is a directory walk.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
use std::time::{Instant, SystemTime};

use tree_sitter::{Language, Parser, Query, QueryCursor, StreamingIterator as _};

/// Files larger than this are generated or vendored more often than written: skipped.
const MAX_FILE_BYTES: u64 = 512 * 1024;
/// A walk stops here; a map of more files would not fit any budget anyway.
const MAX_FILES: usize = 20_000;
/// A signature line is cut to this many characters.
const MAX_SIG: usize = 120;
/// How a question ranks a definition when a model is loaded: graph, BM25 words (with expansion), embedding meaning.
/// Tuned on this repository's 16 bench questions (scripts/bench.sh): meaning-heavy lifted paraphrased questions from MRR
/// 0.09 to 0.28 with code-word questions unchanged (0.77). Sixteen questions are few; re-run the bench before changing.
const W_GRAPH: f64 = 0.1;
const W_WORDS: f64 = 0.3;
const W_MEANING: f64 = 0.6;
/// Query expansion: the code's words at least this close to a question word, at most this many per word, weighed
/// this much (times their similarity) against the question's own.
const EXPAND_MIN_SIM: f32 = 0.5;
/// How much a definition in test code counts, against one in the code.
const TEST_FACTOR: f64 = 0.4;
const EXPAND_PER_TERM: usize = 4;
const EXPAND_WEIGHT: f64 = 0.6;
/// Characters per token, for the budget (code averages a little under four).
const CHARS_PER_TOKEN: usize = 4;
/// Room kept for the "…N definitions cut" line.
const NOTICE_RESERVE: usize = 64;
/// Hub blocking applies from this many files up; in a small project every name looks like a hub.
const HUB_MIN_FILES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Lang {
    Rust,
    Python,
    TypeScript,
    Tsx,
    JavaScript,
    Go,
}

impl Lang {
    fn of(path: &Path) -> Option<Self> {
        Some(match path.extension()?.to_str()? {
            "rs" => Lang::Rust,
            "py" => Lang::Python,
            "ts" | "mts" | "cts" => Lang::TypeScript,
            "tsx" => Lang::Tsx,
            "js" | "jsx" | "mjs" | "cjs" => Lang::JavaScript,
            "go" => Lang::Go,
            _ => return None,
        })
    }

    fn language(self) -> Language {
        match self {
            Lang::Rust => tree_sitter_rust::LANGUAGE.into(),
            Lang::Python => tree_sitter_python::LANGUAGE.into(),
            Lang::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Lang::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Lang::JavaScript => tree_sitter_javascript::LANGUAGE.into(),
            Lang::Go => tree_sitter_go::LANGUAGE.into(),
        }
    }

    /// The grammar's own tags query; TypeScript's extends JavaScript's, as the grammars ship them.
    fn tags(self) -> String {
        match self {
            Lang::Rust => tree_sitter_rust::TAGS_QUERY.into(),
            Lang::Python => tree_sitter_python::TAGS_QUERY.into(),
            Lang::TypeScript | Lang::Tsx => format!("{}\n{}", tree_sitter_javascript::TAGS_QUERY, tree_sitter_typescript::TAGS_QUERY),
            Lang::JavaScript => tree_sitter_javascript::TAGS_QUERY.into(),
            Lang::Go => tree_sitter_go::TAGS_QUERY.into(),
        }
    }
}

/// Compiled once per language and shared: compiling a tags query costs more than parsing most files.
static QUERIES: LazyLock<HashMap<Lang, Option<Query>>> = LazyLock::new(|| {
    [Lang::Rust, Lang::Python, Lang::TypeScript, Lang::Tsx, Lang::JavaScript, Lang::Go].into_iter().map(|l| (l, Query::new(&l.language(), &l.tags()).ok())).collect()
});

/// One definition: a function, type, trait, class, method, constant…
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Def {
    pub name: String,
    /// 1-based.
    pub line: usize,
    /// `function`, `class`, `method`, `interface`, `module`, … as the tags query names it.
    pub kind: String,
    /// The definition's first line, trimmed.
    pub sig: String,
    /// The comment right above it (doc comment, `#`/`//` lines), joined: searched, not drawn.
    pub doc: String,
    /// Defined in test code (a `#[cfg(test)]` module, `test_*`, `*_test.go`, `*.test.ts`…): ranked below the code it
    /// tests, since a question is usually about the code.
    pub test: bool,
}

#[derive(Debug, Clone, Default)]
struct FileTags {
    stamp: Stamp,
    defs: Vec<Def>,
    /// Identifier → how often this file uses it (definitions excluded).
    refs: HashMap<String, u32>,
    /// One unit vector per definition, when an embedder is loaded.
    vecs: Vec<Vec<f32>>,
}

/// What a refresh did.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Refresh {
    pub files: usize,
    pub parsed: usize,
    pub defs: usize,
    pub ms: f64,
}

/// A hit from [`RepoMap::search`].
#[derive(Debug, Clone, PartialEq)]
pub struct Hit {
    /// Relative to the root.
    pub path: PathBuf,
    pub def: Def,
    pub score: f64,
}

pub struct RepoMap {
    root: PathBuf,
    files: BTreeMap<PathBuf, FileTags>,
    embedder: Option<std::sync::Arc<Embedder>>,
    /// Every word the code uses in names and comments, embedded once: what a question's words are matched against
    /// when they are not the code's own.
    vocab: HashMap<String, Vec<f32>>,
    /// Languages registered with [`RepoMap::with_language`], tried before the built-ins.
    plugins: Vec<std::sync::Arc<lang::Registered>>,
}

/// A local static embedding model (Model2Vec): a token-table lookup and a mean, no network, no GPU — microseconds per
/// definition. With the `embed` feature off, or no model on disk, the map ranks by graph and words alone.
pub struct Embedder {
    #[cfg(feature = "embed")]
    model: model2vec_rs::model::StaticModel,
}

impl Embedder {
    /// `CORDATA_EMBED_MODEL`, else `~/.cordata/models/potion-code-16M` if it is there. Never downloads.
    pub fn from_env() -> Option<Self> {
        let dir = std::env::var_os("CORDATA_EMBED_MODEL").map(PathBuf::from).or_else(|| {
            let home = harness_security::env::var_cordata_home().map(PathBuf::from).or_else(|| harness_security::env::var_home().map(|h| PathBuf::from(h).join(".cordata")))?;
            Some(home.join("models/potion-code-16M"))
        })?;
        dir.join("model.safetensors").is_file().then(|| Self::load(&dir)).flatten()
    }

    #[cfg(feature = "embed")]
    pub fn load(dir: &Path) -> Option<Self> {
        model2vec_rs::model::StaticModel::from_pretrained(dir, None, Some(true), None).ok().map(|model| Self { model })
    }

    #[cfg(not(feature = "embed"))]
    pub fn load(_dir: &Path) -> Option<Self> {
        None
    }

    fn encode(&self, texts: &[String]) -> Vec<Vec<f32>> {
        #[cfg(feature = "embed")]
        {
            self.model.encode(texts).into_iter().map(unit).collect()
        }
        #[cfg(not(feature = "embed"))]
        {
            texts.iter().map(|_| Vec::new()).collect()
        }
    }
}

#[cfg_attr(not(feature = "embed"), allow(dead_code))]
fn unit(mut v: Vec<f32>) -> Vec<f32> {
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    if n > 0.0 {
        v.iter_mut().for_each(|x| *x /= n);
    }
    v
}

fn dot(a: &[f32], b: &[f32]) -> f32 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

/// What a definition is about, for the embedder: its name in words, its signature and its comment.
fn def_text(path: &Path, d: &Def) -> String {
    format!("{} {} {} {}", words(&d.name).join(" "), d.sig, d.doc, path.file_stem().map(|s| s.to_string_lossy()).unwrap_or_default())
}

impl RepoMap {
    pub fn new(root: &Path) -> Self {
        Self { root: root.canonicalize().unwrap_or_else(|_| root.to_path_buf()), files: BTreeMap::new(), embedder: None, vocab: HashMap::new(), plugins: Vec::new() }
    }

    /// Ranks with `embedder` too (definitions are embedded as they are parsed; set it before the first refresh).
    pub fn with_embedder(mut self, embedder: Option<std::sync::Arc<Embedder>>) -> Self {
        self.embedder = embedder;
        self
    }

    /// Maps files with these extensions with `plugin`'s grammar too (set it before the first refresh). `Err` when the
    /// plugin's tags query does not compile.
    pub fn with_language(mut self, plugin: impl LanguagePlugin + 'static) -> Result<Self, String> {
        self.plugins.push(lang::Registered::new(plugin)?);
        Ok(self)
    }

    fn grammar_of(&self, path: &Path) -> Option<lang::Grammar> {
        let ext = path.extension()?.to_str()?;
        self.plugins.iter().find(|p| p.handles(ext)).map(|p| lang::Grammar::Plugin(p.clone())).or_else(|| Lang::of(path).map(lang::Grammar::Builtin))
    }

    /// Walks the tree (gitignore-aware) and re-parses only files that are new or changed; forgets deleted ones.
    pub fn refresh(&mut self) -> Refresh {
        let start = Instant::now();
        let mut seen: Vec<(PathBuf, lang::Grammar, Stamp)> = Vec::new();
        let walk = ignore::WalkBuilder::new(&self.root).hidden(true).git_ignore(true).require_git(false).build();
        for entry in walk.flatten() {
            if seen.len() >= MAX_FILES {
                break;
            }
            let path = entry.path();
            let Some(lang) = self.grammar_of(path) else { continue };
            let Ok(meta) = entry.metadata() else { continue };
            if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
                continue;
            }
            let Ok(rel) = path.strip_prefix(&self.root) else { continue };
            seen.push((rel.to_path_buf(), lang, (meta.len(), meta.modified().ok())));
        }
        let stale: Vec<(PathBuf, lang::Grammar, Stamp)> =
            seen.iter().filter(|(rel, _, stamp)| self.files.get(rel).is_none_or(|f| f.stamp != *stamp)).cloned().collect();
        let parsed = parse_all(&self.root, &stale);
        let keep: HashSet<&PathBuf> = seen.iter().map(|(rel, _, _)| rel).collect();
        self.files.retain(|rel, _| keep.contains(rel));
        let count = parsed.len();
        let mut parsed = parsed;
        if let Some(e) = &self.embedder {
            for (rel, f) in &mut parsed {
                let texts: Vec<String> = f.defs.iter().map(|d| def_text(rel, d)).collect();
                f.vecs = if texts.is_empty() { Vec::new() } else { e.encode(&texts) };
            }
        }
        self.files.extend(parsed);
        if let Some(e) = &self.embedder {
            let fresh: Vec<String> = self
                .files
                .values()
                .flat_map(|f| f.defs.iter().flat_map(|d| words(&d.name).into_iter().chain(words(&d.doc))))
                .filter(|w| !self.vocab.contains_key(w) && !w.chars().all(|c| c.is_ascii_digit()))
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            if !fresh.is_empty() {
                let vecs = e.encode(&fresh);
                self.vocab.extend(fresh.into_iter().zip(vecs));
            }
        }
        Refresh { files: self.files.len(), parsed: count, defs: self.files.values().map(|f| f.defs.len()).sum(), ms: start.elapsed().as_secs_f64() * 1e3 }
    }

    /// The question's words, plus — with a model — the code's own words nearest each one in meaning, so "persist the
    /// conversation" also searches `save`, `session`, `history`.
    fn expand(&self, terms: &HashSet<String>) -> HashMap<String, f64> {
        let mut out: HashMap<String, f64> = terms.iter().map(|t| (t.clone(), 1.0)).collect();
        // Morphological stemming & plural variants: e.g. need <-> needs, rule <-> rules
        for t in terms {
            let st = stem(t);
            if st != *t && st.len() >= 3 {
                out.entry(st).or_insert(0.9);
            }
        }
        let Some(e) = &self.embedder else { return out };
        // Every question word, even one the code uses: "persist" is in this repository, but the code that persists says
        // "save".
        let foreign: Vec<String> = terms.iter().cloned().collect();
        if foreign.is_empty() || self.vocab.is_empty() {
            return out;
        }
        for (term, q) in foreign.iter().zip(e.encode(&foreign)) {
            let mut near: Vec<(&String, f32)> = self.vocab.iter().map(|(w, v)| (w, dot(&q, v))).filter(|(_, s)| *s >= EXPAND_MIN_SIM).collect();
            near.sort_by(|a, b| b.1.total_cmp(&a.1));
            for (w, sim) in near.into_iter().take(EXPAND_PER_TERM) {
                let weight = EXPAND_WEIGHT * f64::from(sim);
                let slot = out.entry(w.clone()).or_default();
                *slot = slot.max(weight);
            }
            let _ = term;
        }
        out
    }

    /// Definitions ranked for `query`, best first. `mentioned` are paths (relative or absolute) the conversation names.
    pub fn search(&self, query: &str, mentioned: &[&str], limit: usize) -> Vec<Hit> {
        let mut hits = self.rank(query, mentioned);
        hits.truncate(limit);
        hits
    }

    /// The map itself: the best-ranked definitions grouped by file, cut to `budget_tokens`.
    ///
    /// ```text
    /// crates/cordata-guard/src/redact.rs
    ///   98│ pub fn scrub(text: &str) -> (String, usize) {
    /// …12 definitions cut; tokens=2400 would fit all
    /// ```
    ///
    /// Seeding (T6): with a question, each of its words first gets its best-ranked definition that names it, so no
    /// word of the question goes unanswered while the budget lasts; then the rest in rank order. Whatever does not fit
    /// is counted in a last line, with the budget that would fit it all (T8), instead of being cut silently.
    pub fn render(&self, query: &str, mentioned: &[&str], budget_tokens: usize) -> String {
        // The cut line's room comes out of the budget too, so the whole map stays within it.
        let budget = (budget_tokens * CHARS_PER_TOKEN).saturating_sub(NOTICE_RESERVE);
        let ranked = self.rank(query, mentioned);
        let mut order: Vec<usize> = Vec::with_capacity(ranked.len());
        for term in words(query) {
            let stemmed = stem(&term);
            let seed = ranked.iter().position(|h| h.score > 0.0 && words(&h.def.name).iter().any(|w| *w == term || stem(w) == stemmed));
            if let Some(at) = seed.filter(|at| !order.contains(at)) {
                order.push(at);
            }
        }
        let seeded = order.clone();
        order.extend((0..ranked.len()).filter(|i| !seeded.contains(i)));
        let relevant = |h: &Hit| query.trim().is_empty() || h.score > 0.0;
        let mut by_file: Vec<(PathBuf, Vec<Def>)> = Vec::new();
        let (mut used, mut cut, mut wanted) = (0usize, 0usize, 0usize);
        let mut headers: HashSet<&Path> = HashSet::new();
        for &at in &order {
            let hit = &ranked[at];
            let line = format!("  {:>4}│ {}\n", hit.def.line, hit.def.sig);
            if relevant(hit) {
                wanted += line.len() + if headers.insert(hit.path.as_path()) { hit.path.as_os_str().len() + 1 } else { 0 };
            }
            let header = if by_file.iter().any(|(p, _)| *p == hit.path) { 0 } else { hit.path.as_os_str().len() + 1 };
            if used + header + line.len() > budget {
                cut += usize::from(relevant(hit));
                continue;
            }
            used += header + line.len();
            match by_file.iter_mut().find(|(p, _)| *p == hit.path) {
                Some((_, defs)) => defs.push(hit.def.clone()),
                None => by_file.push((hit.path.clone(), vec![hit.def.clone()])),
            }
        }
        let mut out = String::with_capacity(used + 64);
        for (path, mut defs) in by_file {
            defs.sort_by_key(|d| d.line);
            out.push_str(&path.to_string_lossy());
            out.push('\n');
            for def in defs {
                out.push_str(&format!("  {:>4}│ {}\n", def.line, def.sig));
            }
        }
        if cut > 0 {
            // The budget that fits it all includes the room this renderer keeps for the cut line.
            let notice = format!("…{cut} definitions cut; tokens={} would fit all\n", (wanted + NOTICE_RESERVE).div_ceil(CHARS_PER_TOKEN));
            // Under a tiny budget even the notice does not fit: then it is left out rather than overrun the budget.
            if out.len() + notice.len() <= budget_tokens * CHARS_PER_TOKEN {
                out.push_str(&notice);
            }
        }
        out
    }

    fn rank(&self, query: &str, mentioned: &[&str]) -> Vec<Hit> {
        let files: Vec<(&PathBuf, &FileTags)> = self.files.iter().collect();
        let n = files.len();
        if n == 0 {
            return Vec::new();
        }
        let terms: HashSet<String> = words(query).into_iter().collect();
        let index: HashMap<&Path, usize> = files.iter().enumerate().map(|(i, (p, _))| (p.as_path(), i)).collect();

        // Who defines each name.
        let mut definers: HashMap<&str, Vec<usize>> = HashMap::new();
        for (i, (_, f)) in files.iter().enumerate() {
            for d in &f.defs {
                let list = definers.entry(d.name.as_str()).or_default();
                if list.last() != Some(&i) {
                    list.push(i);
                }
            }
        }

        // Personalisation: the files the conversation names and those whose path or definitions share its words.
        let mut personal = vec![0.0f64; n];
        for m in mentioned {
            let p = Path::new(m);
            let rel = p.strip_prefix(&self.root).unwrap_or(p);
            if let Some(&i) = index.get(rel) {
                personal[i] += 10.0;
            }
        }
        if !terms.is_empty() {
            for (i, (path, f)) in files.iter().enumerate() {
                let path_hits = words(&path.to_string_lossy()).iter().filter(|w| terms.contains(*w)).count();
                let def_hits = f.defs.iter().filter(|d| words(&d.name).iter().any(|w| terms.contains(w))).count();
                personal[i] += path_hits as f64 + (def_hits as f64).sqrt();
            }
        }
        let total: f64 = personal.iter().sum();
        if total == 0.0 {
            personal.iter_mut().for_each(|p| *p = 1.0 / n as f64);
        } else {
            personal.iter_mut().for_each(|p| *p /= total);
        }

        // Hubs: a name that most files refer to (a logger, a common helper) carries no signal about any one question.
        let mut referencers: HashMap<&str, usize> = HashMap::new();
        for (_, f) in &files {
            for name in f.refs.keys() {
                *referencers.entry(name.as_str()).or_default() += 1;
            }
        }
        let hub_of = |name: &str| if n >= HUB_MIN_FILES && referencers.get(name).is_some_and(|&c| c * 2 > n) { 0.1 } else { 1.0 };

        // Edges: user file → definer file, weighted as Aider weighs them.
        // (definer, weight, name, hub factor): the factor is looked up once per edge, not in the PageRank loop.
        let mut edges: Vec<Vec<(usize, f64, &str, f64)>> = vec![Vec::new(); n];
        for (i, (_, f)) in files.iter().enumerate() {
            for (name, &count) in &f.refs {
                let Some(defs) = definers.get(name.as_str()) else { continue };
                let mut mul = 1.0;
                if words(name).iter().any(|w| terms.contains(w)) {
                    mul *= 10.0;
                }
                if name.len() >= 8 && (name.contains('_') || name.chars().any(char::is_uppercase)) {
                    mul *= 10.0;
                }
                if name.starts_with('_') {
                    mul *= 0.1;
                }
                if defs.len() > 5 {
                    mul *= 0.1; // `new`, `run`, `from`: defined everywhere, says nothing
                }
                let w = mul * f64::from(count).sqrt();
                let hub = hub_of(name);
                for &d in defs {
                    if d != i {
                        edges[i].push((d, w, name.as_str(), hub));
                    }
                }
            }
        }
        let out_weight: Vec<f64> = edges.iter().map(|e| e.iter().map(|(_, w, _, _)| w).sum()).collect();

        // Personalised PageRank.
        let mut rank = personal.clone();
        for _ in 0..30 {
            let mut next: Vec<f64> = personal.iter().map(|p| 0.15 * p).collect();
            let mut dangling = 0.0;
            for i in 0..n {
                if out_weight[i] == 0.0 {
                    dangling += rank[i];
                    continue;
                }
                for &(d, w, _, hub) in &edges[i] {
                    // A hub (referred to by most files) passes on a tenth of what flows to it: per-file weights are
                    // normalised, so only damping the flow itself keeps a logger from collecting every file's rank.
                    next[d] += 0.85 * rank[i] * w / out_weight[i] * hub;
                }
            }
            for (x, p) in next.iter_mut().zip(&personal) {
                *x += 0.85 * dangling * p;
            }
            rank = next;
        }

        // Each definition takes the rank flowing to it through its name, plus a floor from its own file.
        let mut def_rank: HashMap<(usize, &str), f64> = HashMap::new();
        for i in 0..n {
            for &(d, w, name, hub) in &edges[i] {
                *def_rank.entry((d, name)).or_default() += rank[i] * w / out_weight[i] * hub;
            }
        }
        let bm25 = Bm25::new(&files, &self.expand(&terms));
        // Graph rank spans orders of magnitude (and is 0 for a file nothing reaches): compare it on a log scale, 0..1.
        // With a question, its words decide most of the order and the graph breaks ties towards what the code actually
        // uses; without one, the graph alone.
        let graph: Vec<Vec<f64>> = files
            .iter()
            .enumerate()
            .map(|(i, (_, f))| f.defs.iter().map(|d| (def_rank.get(&(i, d.name.as_str())).copied().unwrap_or(0.0) + 0.01 * rank[i] + 1e-12).ln()).collect())
            .collect();
        let (lo, hi) = graph.iter().flatten().fold((f64::MAX, f64::MIN), |(lo, hi), g| (lo.min(*g), hi.max(*g)));
        // Meaning, when a model is loaded: cosine to the question, scaled 0..1 by the best match.
        let query_vec = self.embedder.as_ref().filter(|_| !terms.is_empty()).and_then(|e| e.encode(&[query.to_owned()]).pop()).filter(|v| !v.is_empty());
        let sims: Option<Vec<Vec<f64>>> = query_vec.map(|q| files.iter().map(|(_, f)| f.vecs.iter().map(|v| f64::from(dot(&q, v)).max(0.0)).collect()).collect());
        let best_sim = sims.as_ref().map_or(1.0, |s| s.iter().flatten().fold(0.0f64, |m, x| m.max(*x)).max(1e-9));
        let mut hits: Vec<Hit> = Vec::new();
        let mut parts: Vec<(f64, f64, Option<f64>)> = Vec::new();
        for (i, (path, f)) in files.iter().enumerate() {
            for (j, d) in f.defs.iter().enumerate() {
                let g = if hi > lo { (graph[i][j] - lo) / (hi - lo) } else { 1.0 };
                let sim = sims.as_ref().and_then(|s| s[i].get(j)).map(|x| x / best_sim);
                // Test code answers fewer questions than the code it tests: it ranks lower, never disappears.
                let t = if d.test { TEST_FACTOR } else { 1.0 };
                parts.push((g * t, bm25.score(i, j) * t, sim.map(|m| m * t)));
                hits.push(Hit { path: (*path).clone(), def: d.clone(), score: 0.0 });
            }
        }
        if terms.is_empty() {
            for (h, (g, _, _)) in hits.iter_mut().zip(&parts) {
                h.score = *g;
            }
        } else if sims.is_none() {
            for (h, (g, w, _)) in hits.iter_mut().zip(&parts) {
                h.score = 0.25 * g + 0.75 * w;
            }
        } else {
            // A linear blend: on this repository's questions it beat reciprocal-rank fusion and is simpler.
            for (h, (g, w, m)) in hits.iter_mut().zip(&parts) {
                h.score = W_GRAPH * g + W_WORDS * w + W_MEANING * m.unwrap_or(0.0);
            }
        }
        hits.sort_by(|a, b| b.score.total_cmp(&a.score).then_with(|| a.path.cmp(&b.path)).then_with(|| a.def.line.cmp(&b.def.line)));
        hits
    }
}

/// BM25 over each definition's name, signature and path words, normalised to 0..1 across the repository.
struct Bm25 {
    scores: HashMap<(usize, usize), f64>,
}

impl Bm25 {
    /// `terms` with a weight each: the question's own words count 1, words added by [`RepoMap::expand`] less.
    fn new(files: &[(&PathBuf, &FileTags)], terms: &HashMap<String, f64>) -> Self {
        let mut scores = HashMap::new();
        if terms.is_empty() {
            return Self { scores };
        }
        let docs: Vec<((usize, usize), Vec<String>)> = files
            .iter()
            .enumerate()
            .flat_map(|(i, (path, f))| {
                let path_words = words(&path.to_string_lossy());
                f.defs.iter().enumerate().map(move |(j, d)| {
                    let mut w = words(&d.name);
                    // The name counts 3x: it is the most deliberate word in the definition.
                    w.extend(words(&d.name));
                    w.extend(words(&d.name));
                    w.extend(words(&d.sig));
                    w.extend(words(&d.doc));
                    w.extend(path_words.iter().cloned());
                    let stems: Vec<String> = w.iter().map(|x| stem(x)).filter(|s| s.len() >= 3 && !w.contains(s)).collect();
                    w.extend(stems);
                    ((i, j), w)
                })
            })
            .collect();
        let n = docs.len() as f64;
        let avg = docs.iter().map(|(_, w)| w.len()).sum::<usize>() as f64 / n.max(1.0);
        let mut df: HashMap<&str, f64> = HashMap::new();
        for (_, w) in &docs {
            for t in w.iter().filter(|t| terms.contains_key(*t)).collect::<HashSet<_>>() {
                *df.entry(t.as_str()).or_default() += 1.0;
            }
        }
        let (k1, b) = (1.2, 0.75);
        let mut best: f64 = 0.0;
        for (key, w) in &docs {
            let len = w.len() as f64;
            let mut s = 0.0;
            for (t, weight) in terms {
                let tf = w.iter().filter(|x| *x == t).count() as f64;
                if tf == 0.0 {
                    continue;
                }
                let idf = ((n - df[t.as_str()] + 0.5) / (df[t.as_str()] + 0.5) + 1.0).ln();
                s += weight * idf * tf * (k1 + 1.0) / (tf + k1 * (1.0 - b + b * len / avg));
            }
            if s > 0.0 {
                // Boost definitions where the name directly contains query terms or stems
                let def = &files[key.0].1.defs[key.1];
                let name_words: Vec<String> = words(&def.name);
                let name_matches = name_words.iter().filter(|nw| terms.contains_key(*nw) || terms.contains_key(&stem(nw))).count();
                if name_matches > 0 {
                    s *= 1.0 + 0.35 * name_matches as f64;
                }
                best = best.max(s);
                scores.insert(*key, s);
            }
        }
        scores.values_mut().for_each(|s| *s /= best);
        Self { scores }
    }

    fn score(&self, file: usize, def: usize) -> f64 {
        self.scores.get(&(file, def)).copied().unwrap_or(0.0)
    }
}

/// Lower-case words of an identifier, path or sentence: `parseMcpConfig` and `parse_mcp_config` both give
/// `parse mcp config`. Words under three letters and a few stop words carry nothing.
pub fn words(text: &str) -> Vec<String> {
    const STOP: &[&str] = &["the", "and", "for", "with", "from", "that", "this", "where", "what", "how", "does", "into", "fn", "pub", "let", "mut", "self", "src", "crates", "impl"];
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        let mut word = String::new();
        let mut prev_lower = false;
        for c in raw.chars() {
            if c.is_uppercase() && prev_lower {
                out.push(std::mem::take(&mut word));
            }
            prev_lower = c.is_lowercase() || c.is_ascii_digit();
            word.extend(c.to_lowercase());
        }
        out.push(word);
    }
    out.retain(|w| w.len() >= 3 && !STOP.contains(&w.as_str()));
    out
}

/// Canonical stem / morphological base for English identifiers and query terms.
/// Fast, deterministic, handles plurals, -ed, -ing, and common derivations.
pub fn stem(word: &str) -> String {
    let mut s = word.to_lowercase();
    if s.len() <= 3 || !s.is_ascii() {
        return s;
    }
    // 1. Plurals and 3rd person singular forms
    if s.ends_with("ies") && s.len() > 4 {
        s.truncate(s.len() - 3);
        s.push('y');
    } else if s.ends_with("es") && s.len() > 4 && (s.ends_with("shes") || s.ends_with("ches") || s.ends_with("sses") || s.ends_with("xes") || s.ends_with("zes")) {
        s.truncate(s.len() - 2);
    } else if s.ends_with('s') && !s.ends_with("ss") && !s.ends_with("us") && !s.ends_with("is") && s.len() > 3 {
        s.truncate(s.len() - 1);
    }

    // 2. Past tense and participles (-ed)
    if s.ends_with("eed") && s.len() > 4 {
        s.truncate(s.len() - 1);
    } else if s.ends_with("ed") && s.len() > 4 {
        s.truncate(s.len() - 2);
        if s.len() > 3 {
            let bytes = s.as_bytes();
            if bytes[bytes.len() - 1] == bytes[bytes.len() - 2] && !matches!(bytes[bytes.len() - 1], b'l' | b's' | b'z') {
                s.truncate(s.len() - 1);
            }
        }
    }

    // 3. Progressive participle (-ing)
    if s.ends_with("ing") && s.len() > 5 {
        s.truncate(s.len() - 3);
        if s.len() > 3 {
            let bytes = s.as_bytes();
            if bytes[bytes.len() - 1] == bytes[bytes.len() - 2] && !matches!(bytes[bytes.len() - 1], b'l' | b's' | b'z') {
                s.truncate(s.len() - 1);
            }
        }
    }

    // 4. Nominal suffixes (-tion)
    if s.ends_with("tion") && s.len() > 5 {
        s.truncate(s.len() - 3);
    }

    s
}

/// A file's size and modification time: what tells a refresh it changed.
type Stamp = (u64, Option<SystemTime>);

/// Parses `stale` across the machine's cores; each thread keeps its own parser.
fn parse_all(root: &Path, stale: &[(PathBuf, lang::Grammar, Stamp)]) -> Vec<(PathBuf, FileTags)> {
    if stale.is_empty() {
        return Vec::new();
    }
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get()).min(stale.len()).max(1);
    let chunk = stale.len().div_ceil(threads);
    std::thread::scope(|scope| {
        let jobs: Vec<_> = stale
            .chunks(chunk)
            .map(|part| {
                scope.spawn(move || {
                    let mut parser = Parser::new();
                    // A file that cannot be read or parsed is kept empty with its stamp, so it is not retried every refresh.
                    part.iter().map(|(rel, lang, stamp)| {
                        let mut parsed = std::fs::read_to_string(root.join(rel)).ok().and_then(|text| tags(&mut parser, lang, &text));
                        if is_test_path(rel) && let Some(f) = parsed.as_mut() {
                            f.defs.iter_mut().for_each(|d| d.test = true);
                        }
                        (rel.clone(), FileTags { stamp: *stamp, ..parsed.unwrap_or_default() })
                    }).collect::<Vec<_>>()
                })
            })
            .collect();
        jobs.into_iter().flat_map(|j| j.join().unwrap_or_default()).collect()
    })
}

/// Up to six comment lines directly above `row` (skipping attributes and decorators), or a Python docstring's first
/// lines just inside the definition.
fn doc_above(lines: &[&str], row: usize, node: tree_sitter::Node, text: &str) -> String {
    let mut doc: Vec<&str> = Vec::new();
    let mut r = row;
    while r > 0 && doc.len() < 6 {
        r -= 1;
        let l = lines.get(r).map_or("", |l| l.trim());
        if let Some(c) = l.strip_prefix("///").or_else(|| l.strip_prefix("//!")).or_else(|| l.strip_prefix("//")).or_else(|| l.strip_prefix('#').filter(|_| !l.starts_with("#["))).or_else(|| l.strip_prefix("* ")).or_else(|| l.strip_prefix("/**")) {
            doc.push(c.trim());
        } else if l.starts_with("#[") || l.starts_with('@') || l == "*/" {
            continue;
        } else {
            break;
        }
    }
    doc.reverse();
    if doc.is_empty() {
        let mut end = node.end_byte().min(node.start_byte() + 600);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        let body = &text[node.start_byte()..end];
        if let Some(i) = body.find("\"\"\"") {
            return body[i + 3..].split("\"\"\"").next().unwrap_or("").lines().take(3).collect::<Vec<_>>().join(" ");
        }
    }
    doc.join(" ")
}

/// A file that holds only tests: `tests/`, `__tests__/`, `test_*.py`, `*_test.go`, `*.test.ts`, `*.spec.js`…
fn is_test_path(rel: &Path) -> bool {
    let s = rel.to_string_lossy();
    let name = rel.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    s.split('/').any(|part| part == "tests" || part == "__tests__" || part == "test")
        || name.starts_with("test_")
        || name.ends_with("_test.go")
        || name.ends_with("_test.py")
        || [".test.", ".spec."].iter().any(|m| name.contains(m))
}

/// The kinds of leaf node that name something a file uses.
const IDENT_KINDS: &[&str] = &["identifier", "type_identifier", "field_identifier", "property_identifier", "shorthand_property_identifier", "package_identifier"];

fn tags(parser: &mut Parser, grammar: &lang::Grammar, text: &str) -> Option<FileTags> {
    let (query, language, marker) = match grammar {
        lang::Grammar::Builtin(l) => (QUERIES.get(l)?.as_ref()?, l.language(), (*l == Lang::Rust).then_some("#[cfg(test)]")),
        lang::Grammar::Plugin(p) => (p.query.as_ref()?, p.plugin.language(), p.plugin.test_marker()),
    };
    parser.set_language(&language).ok()?;
    let tree = parser.parse(text, None)?;
    let names = query.capture_names();
    let lines: Vec<&str> = text.lines().collect();
    let mut defs = Vec::new();
    let mut def_spans = HashSet::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(query, tree.root_node(), text.as_bytes());
    while let Some(m) = matches.next() {
        let mut name = None;
        let mut kind = None;
        for c in m.captures {
            let cap = names[c.index as usize];
            if cap == "name" {
                name = Some(c.node);
            } else if let Some(k) = cap.strip_prefix("definition.") {
                kind = Some((k, c.node));
            }
        }
        let (Some(name), Some((kind, node))) = (name, kind) else { continue };
        let Ok(name_text) = name.utf8_text(text.as_bytes()) else { continue };
        def_spans.insert(name.byte_range());
        let first = text[node.start_byte()..].lines().next().unwrap_or("").trim();
        let sig: String = first.chars().take(MAX_SIG).collect();
        let row = node.start_position().row;
        defs.push(Def { name: name_text.to_owned(), line: row + 1, kind: kind.to_owned(), sig, doc: doc_above(&lines, row, node, text), test: false });
    }
    defs.sort_by_key(|d| d.line);
    defs.dedup_by(|a, b| a.line == b.line && a.name == b.name);
    // Rust keeps tests at the bottom of the file in `#[cfg(test)]` modules; other languages name them.
    let test_from = marker.and_then(|m| lines.iter().position(|l| l.trim_start().starts_with(m)).map(|r| r + 1));
    for d in &mut defs {
        d.test = test_from.is_some_and(|from| d.line > from) || d.name.starts_with("test_") || d.name.starts_with("Test");
    }

    let mut refs: HashMap<String, u32> = HashMap::new();
    let mut walk = tree.walk();
    let mut descend = true;
    loop {
        let node = walk.node();
        if descend && node.child_count() == 0 && IDENT_KINDS.contains(&node.kind()) && !def_spans.contains(&node.byte_range())
            && let Ok(t) = node.utf8_text(text.as_bytes())
            && t.len() > 1
        {
            *refs.entry(t.to_owned()).or_default() += 1;
        }
        if descend && walk.goto_first_child() {
            continue;
        }
        if walk.goto_next_sibling() {
            descend = true;
            continue;
        }
        if !walk.goto_parent() {
            break;
        }
        descend = false;
    }
    Some(FileTags { stamp: (0, None), defs, refs, vecs: Vec::new() })
}

/// One map per project for a process, refreshed on each use (a stat walk when nothing changed); at most
/// [`cache::MAX_PROJECTS`], least recently used evicted first (B10).
static MAPS: LazyLock<Mutex<cache::Lru<RepoMap>>> = LazyLock::new(|| Mutex::new(cache::Lru::new(cache::MAX_PROJECTS)));

/// [`RepoMap::render`] for `root`, from a map kept warm across calls.
pub fn render_cached(root: &Path, query: &str, mentioned: &[&str], budget_tokens: usize) -> String {
    let key = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let Ok(mut maps) = MAPS.lock() else { return String::new() };
    static EMBEDDER: LazyLock<Option<std::sync::Arc<Embedder>>> = LazyLock::new(|| Embedder::from_env().map(std::sync::Arc::new));
    let map = maps.get_or_insert_with(&key, || RepoMap::new(&key).with_embedder(EMBEDDER.clone()));
    map.refresh();
    map.render(query, mentioned, budget_tokens)
}

pub mod cache;
pub mod lang;

pub use lang::LanguagePlugin;

#[cfg(test)]
mod tests;

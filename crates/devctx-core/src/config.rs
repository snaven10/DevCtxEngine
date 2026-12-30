//! Project configuration: the `.devctx/config.yaml` schema and discovery.
//!
//! Local-first by design: there is no shared vector store and no remote
//! runtime, so the schema carries only what a single machine needs
//! (see `docs/architecture-spec.md` §7).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};

/// Relative path of the config file inside a project.
pub const CONFIG_FILE_NAME: &str = ".devctx/config.yaml";

/// UI / summary language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Language {
    /// English (default).
    #[default]
    En,
    /// Spanish.
    Es,
}

/// Offline policy for model/network access.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Offline {
    /// Decide automatically based on availability (default).
    #[default]
    Auto,
    /// Force offline.
    True,
    /// Force online.
    False,
}

/// Where local ONNX models run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Device {
    /// CPU (default).
    #[default]
    Cpu,
    /// NVIDIA GPU via the CUDA execution provider. Needs a binary built with
    /// `--features gpu`; otherwise it warns and runs on CPU.
    Cuda,
}

impl Device {
    /// Apply the `DEVCTX_DEVICE` (`cpu` | `cuda`) override, if set and valid.
    pub fn with_env_override(self) -> Self {
        match std::env::var("DEVCTX_DEVICE") {
            Ok(v) if v.trim().eq_ignore_ascii_case("cuda") => Self::Cuda,
            Ok(v) if v.trim().eq_ignore_ascii_case("cpu") => Self::Cpu,
            _ => self,
        }
    }
}

/// `project:` section.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Project {
    /// Human-friendly project name.
    #[serde(default)]
    pub name: String,
    /// Absolute path to the project root.
    #[serde(default)]
    pub path: String,
    /// Group this repository belongs to: a product built from several
    /// repositories that share knowledge without it being universal.
    ///
    /// A four-repository product has memories that are neither `local` (a
    /// sibling repo needs them) nor `global` (an unrelated project does not).
    /// Naming the group here puts them in a tier of their own. Empty means the
    /// repository stands alone and only `local`/`global` apply.
    #[serde(default)]
    pub group: String,
}

/// `embeddings:` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Embeddings {
    /// Provider key: `local` (default), `openai`, `voyage`, `custom`.
    #[serde(default = "default_provider")]
    pub provider: String,
    /// Model key from the registry (e.g. `minilm-l6`, `ml-granite`).
    #[serde(default = "default_model")]
    pub model: String,
    /// Directory holding a user-defined ONNX model (e.g. Granite): the ONNX file
    /// plus `tokenizer.json`/`config.json`. Overrides `DEVCTX_MODEL_DIR`; empty
    /// falls back to that env var. Lets you pin the model path in the config so
    /// no shell export is needed.
    #[serde(default)]
    pub model_dir: String,
    /// Offline policy.
    #[serde(default)]
    pub offline: Offline,
    /// Where the local model runs: `cpu` (default) or `cuda`. `DEVCTX_DEVICE`
    /// overrides it. `cuda` needs a binary built with `--features gpu`.
    #[serde(default)]
    pub device: Device,
}

impl Default for Embeddings {
    fn default() -> Self {
        Self {
            provider: default_provider(),
            model: default_model(),
            model_dir: String::new(),
            offline: Offline::default(),
            device: Device::default(),
        }
    }
}

fn default_provider() -> String {
    "local".to_string()
}

fn default_model() -> String {
    "minilm-l6".to_string()
}

fn default_metric() -> String {
    "cosine".to_string()
}

/// On by default: measured 84 ms → 49 ms on a 17k-vector store with recall@10
/// unchanged, so the only thing defaulting it off bought was a slower search
/// nobody asked for.
fn default_hnsw() -> bool {
    true
}

impl Default for Storage {
    fn default() -> Self {
        Self {
            db_path: String::new(),
            hnsw: default_hnsw(),
            metric: default_metric(),
            fts: false,
        }
    }
}

/// `storage:` section. Solo-local: a single DuckDB file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Storage {
    /// Path to the DuckDB database file. Empty => derived from `state_dir`.
    #[serde(default)]
    pub db_path: String,
    /// Build a VSS HNSW index for approximate nearest-neighbor search after
    /// indexing (requires the DuckDB VSS extension). Off => brute-force cosine.
    #[serde(default = "default_hnsw")]
    pub hnsw: bool,
    /// Distance metric for the HNSW index: `cosine` (default) or `ip`.
    ///
    /// `ip` (inner product) skips the norm computation cosine pays on every
    /// comparison, so it is measurably cheaper — but the two only rank
    /// identically when the embeddings are **unit-normalized**. The local
    /// providers normalize; an API or custom provider that does not would
    /// silently rank by magnitude instead of direction, which is why this is
    /// opt-in rather than the default.
    #[serde(default = "default_metric")]
    pub metric: String,
    /// Build a BM25 full-text index over chunk text after indexing, enabling
    /// `search --keyword` (requires the DuckDB FTS extension).
    #[serde(default)]
    pub fts: bool,
}

/// Paths that are somebody else's code or build output, kept out of the index
/// unless `indexing.default_excludes: false` (all of them) or
/// `indexing.include_build: true` (just `build/`).
///
/// Written as `.gitignore` patterns, so `node_modules/` matches at any depth.
/// They are applied *before* the user's `exclude`, which can therefore
/// re-include with a `!` rule (`!vendor/`, `!/target/`).
///
/// `build/` and `target/` are anchored to the root of the *git repository*
/// (`/build/`, `/target/`; PLAN-008 Q-3) — not to the DevCtxEngine project,
/// which may be a subdirectory of it: the patterns are matched against
/// repo-relative paths. Nested, both are ordinary names for source —
/// `src/x/build/Builder.java`, a Java package `com.acme.target` — while the
/// output of Cargo, Gradle or a root `npm run build` lands at the root. A
/// multi-module build that tracks per-module output adds `target/` (any depth)
/// to `exclude`. `dist/` stays at any depth: a monorepo emits one per package,
/// and it is not a name anyone gives a source directory.
pub const DEFAULT_EXCLUDES: &[&str] = &[
    "node_modules/",
    "/target/",
    "dist/",
    "/build/",
    "vendor/",
    "third_party/",
    "bower_components/",
    "*.min.js",
    "*.generated.*",
];

/// `indexing:` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Indexing {
    /// Keep vendor / generated / build-output paths ([`DEFAULT_EXCLUDES`]) out
    /// of the index even when git tracks them. Default `true`; `false` turns
    /// the whole list off. Changing it (or `include_build`, or `exclude`)
    /// makes the next `index` *reconcile* the index against the new set —
    /// prune the files it now excludes, add the tracked files it no longer
    /// excludes — without re-embedding anything else; the reconcile logs how
    /// many files each pattern excluded.
    #[serde(default = "default_true")]
    pub default_excludes: bool,

    /// Opt the root `/build/` back in while the other defaults stay on. For repositories
    /// where `build/` is source (Gradle `buildSrc`-style layouts, a Java
    /// package named `build`) rather than output.
    #[serde(default)]
    pub include_build: bool,

    /// Paths to keep out of the index, written as `.gitignore` patterns
    /// (`target/`, `*.generated.ts`, `docs/vendor/**`).
    ///
    /// Same syntax and same matcher as `.gitignore`, so a pattern behaves the
    /// same here as it would there — and identically whether a file arrives via
    /// `index`, the post-commit hook, or `watch`. This is for code git *does*
    /// track but that is not worth searching; anything already git-ignored is
    /// excluded without needing a rule here.
    #[serde(default)]
    pub exclude: Vec<String>,

    /// The branches to keep indexed, in priority order. Empty means "whatever
    /// is checked out", which is how this behaved before the field existed.
    ///
    /// Declared rather than inferred, and that is the whole point. A repository
    /// with worktrees has several branches live at once, and nothing about the
    /// checked-out one says which of the others matter. Guessing a base from
    /// the git graph gets it wrong in the ordinary case — two feature branches
    /// off the same parent — and gets it wrong silently, answering searches
    /// with another branch's code.
    ///
    /// It is also what makes pruning safe: this list is the definition of what
    /// belongs in the index, so anything else can be dropped. Without it there
    /// is no way to tell a branch worth keeping from one merged and deleted six
    /// weeks ago, and the index only ever grows.
    ///
    /// The first entry is the default: what `devctx index` targets with no
    /// `--branch`, and what search falls back to when the checked-out branch is
    /// not indexed.
    #[serde(default)]
    pub branches: Vec<String>,

    /// Keep the index fresh while a project server is running: watch the work
    /// tree and re-index saved files after a short debounce, and catch edits
    /// the watcher missed when a search finds the work tree stale. Default
    /// `true`. `DEVCTX_AUTO_SYNC` (`0`/`1`) overrides it. MCP sessions talk to
    /// that server, so they inherit the same behaviour.
    #[serde(default = "default_true")]
    pub auto_sync: bool,

    /// Milliseconds to wait after the last change before auto-sync indexes
    /// the pending paths. Default `750`. `DEVCTX_AUTO_SYNC_DEBOUNCE_MS`
    /// overrides it. Editors save in bursts; coalescing avoids re-embedding
    /// the same file three times a second.
    #[serde(default = "default_auto_sync_debounce_ms")]
    pub auto_sync_debounce_ms: u64,
}

fn default_auto_sync_debounce_ms() -> u64 {
    750
}

impl Default for Indexing {
    fn default() -> Self {
        Indexing {
            default_excludes: true,
            include_build: false,
            exclude: Vec::new(),
            branches: Vec::new(),
            auto_sync: true,
            auto_sync_debounce_ms: default_auto_sync_debounce_ms(),
        }
    }
}

impl Indexing {
    /// The patterns the index actually applies: the defaults (unless turned
    /// off, and minus `build/` under `include_build`), then the user's own
    /// `exclude` so a later `!pattern` can re-include one.
    pub fn effective_excludes(&self) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        if self.default_excludes {
            out.extend(
                DEFAULT_EXCLUDES
                    .iter()
                    .filter(|p| !(self.include_build && **p == "/build/"))
                    .map(|p| p.to_string()),
            );
        }
        out.extend(self.exclude.iter().cloned());
        out
    }

    /// The branch to act on when none was named.
    ///
    /// `None` means "use whatever is checked out" — the behaviour of every
    /// version before `branches` existed, and still correct for a repository
    /// with one branch and no worktrees.
    pub fn default_branch(&self) -> Option<&str> {
        self.branches.first().map(String::as_str)
    }

    /// Whether `branch` is one this repository keeps indexed.
    ///
    /// An empty list tracks everything, so that a repository which never
    /// configured this does not suddenly have its index declared invalid.
    pub fn tracks(&self, branch: &str) -> bool {
        self.branches.is_empty() || self.branches.iter().any(|b| b == branch)
    }

    /// Whether auto-sync should run, after the `DEVCTX_AUTO_SYNC` override.
    pub fn auto_sync_enabled(&self) -> bool {
        match std::env::var("DEVCTX_AUTO_SYNC") {
            Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
                "0" | "false" | "off" | "no" => false,
                "1" | "true" | "on" | "yes" => true,
                _ => self.auto_sync,
            },
            Err(_) => self.auto_sync,
        }
    }

    /// Debounce for auto-sync, after `DEVCTX_AUTO_SYNC_DEBOUNCE_MS`.
    pub fn auto_sync_debounce(&self) -> std::time::Duration {
        let ms = std::env::var("DEVCTX_AUTO_SYNC_DEBOUNCE_MS")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(self.auto_sync_debounce_ms)
            .max(50);
        std::time::Duration::from_millis(ms)
    }
}

/// Default of `search.centrality_weight` (PLAN-009 TASK-010): off in 0.10.0.
/// Calibrated on 12 of the 30 cases of the harness, raising it was within
/// the noise (review of TASK-010, MAJOR 1); TASK-016 re-evaluates it on all
/// of them, by language.
pub const DEFAULT_CENTRALITY_WEIGHT: f32 = 0.0;

fn default_centrality_weight() -> f32 {
    DEFAULT_CENTRALITY_WEIGHT
}

/// `search:` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SearchCfg {
    /// How far tests / docs / config hits are demoted (`0.6` each by
    /// default). Not a score multiplier: the factor becomes a number of
    /// *positions* — `round((1 − f) × 10)`, so `0.6` ranks such a hit as if it
    /// were 4 places lower — because scores have no common scale across modes
    /// (cosines cluster around 0.6–0.85, RRF is rank-based, cross-encoder
    /// logits are unbounded). `1.0` stops demoting a kind; `0.0` sends it to
    /// the end of the list. See `devctx_core::KindPenalty`.
    #[serde(default)]
    pub penalty: crate::kind::KindPenalty,
    /// Weight of symbol centrality in hybrid search (PLAN-009 TASK-010,
    /// DD-13): a third list of the rank fusion, the candidates the
    /// retrievers already brought ordered by the global PageRank of the
    /// innermost symbol of each, adding `w / (60 + position + 1)` to each
    /// hit's fused score. It only reorders: nothing a retriever did not
    /// bring is added. `0` turns it off; vector search never uses it. With
    /// `w ≤ 1` the bonus it adds is at most `w / 61`, but against fusion
    /// scores a few thousandths apart that moves hits several places (on one
    /// measured case, from 7th to 1st). Read through [`SearchCfg::centrality`]:
    /// a value outside `[0, 1]`, or not a number, is bounded and warned about.
    /// Off by default (see [`DEFAULT_CENTRALITY_WEIGHT`]).
    #[serde(default = "default_centrality_weight")]
    pub centrality_weight: f32,
}

impl SearchCfg {
    /// The centrality weight to apply: `centrality_weight` within `[0, 1]`,
    /// `0` when it is not a finite number (review of TASK-010, MINOR 4: a
    /// NaN made every hybrid score NaN, and a weight far above 1 replaced
    /// the retrievers' order by centrality).
    pub fn centrality(&self) -> f32 {
        let w = self.centrality_weight;
        if w.is_finite() {
            w.clamp(0.0, 1.0)
        } else {
            0.0
        }
    }

    /// What the config gets wrong in this section: a penalty above 1, a
    /// centrality weight outside `[0, 1]` or not a number.
    pub fn warnings(&self) -> Vec<String> {
        let mut out = self.penalty.warnings();
        let w = self.centrality_weight;
        if !(0.0..=1.0).contains(&w) {
            out.push(format!(
                "search.centrality_weight = {w} is outside [0, 1]: it is used as {}",
                self.centrality()
            ));
        }
        out
    }
}

impl Default for SearchCfg {
    fn default() -> Self {
        SearchCfg {
            penalty: crate::kind::KindPenalty::default(),
            centrality_weight: DEFAULT_CENTRALITY_WEIGHT,
        }
    }
}

/// `reranking:` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reranking {
    /// Whether to rerank search results with a cross-encoder.
    ///
    /// Off by default. Measured on this repository (2026-12-30, 4-core CPU,
    /// pool 40): `ms-marco` takes a warm search from ~0.1 s to ~7.7 s p50 and
    /// moves MRR only from 0.473 to 0.483, while hit@3 falls from 0.56 to 0.48.
    /// The historical built-ins remain slower still. See ADR-15 and
    /// `docs/07-performance.md`.
    ///
    /// Turn it on when ordering matters more than latency. Everything the
    /// retrieval stage returns is available either way. A timeout or a load
    /// failure falls back to retriever order rather than failing the search.
    #[serde(default = "default_rerank_enabled")]
    pub enabled: bool,
    /// Reranker model key. Lightweight downloadable keys: `ms-marco` (English
    /// MiniLM-L6, default), `mmarco-ml` (multilingual MiniLM), `jina-tiny`.
    /// Built-ins kept as options: `jina-turbo`, `bge-base`, `bge-v2-m3`,
    /// `jina-v2`. `custom` loads `model_dir`.
    #[serde(default = "default_reranker")]
    pub model: String,
    /// Directory holding a user-supplied cross-encoder: the ONNX file plus
    /// `tokenizer.json`/`config.json`. Wins over `model` when set, including
    /// for the lightweight keys, so a pinned local copy never hits the network.
    #[serde(default)]
    pub model_dir: String,
    /// How many candidates the cross-encoder is shown.
    ///
    /// This is the ceiling on everything reranking could ever fix: it can only
    /// reorder what it is handed, so an answer ranked below the pool is
    /// invisible to it however good the model is. It is also the whole cost —
    /// the cross-encoder is the slowest stage, and this multiplies it. Deep
    /// pool with a small fast model, or shallow pool with a large one; deep
    /// and large is unusably slow.
    ///
    /// Behaviour questions on this repository have landed at retriever ranks
    /// 27–52, so the default sits at 40: deep enough to see those hits, small
    /// enough that a MiniLM-class model stays interactive.
    #[serde(default = "default_rerank_pool")]
    pub pool: usize,
    /// Where the cross-encoder runs: `cpu` (default) or `cuda`. `DEVCTX_DEVICE`
    /// overrides it. `cuda` needs a binary built with `--features gpu`.
    #[serde(default)]
    pub device: Device,
    /// Wall-clock budget for one rerank call, in milliseconds. `0` disables
    /// the timeout. On expiry the search keeps retriever order.
    #[serde(default = "default_rerank_timeout_ms")]
    pub timeout_ms: u64,
    /// Query–document pairs scored per forward pass. Smaller batches bound
    /// peak memory (`batch × sequence length`); larger ones can be faster on
    /// a small model. `DEVCTX_RERANK_BATCH_SIZE` overrides this.
    #[serde(default = "default_rerank_batch_size")]
    pub batch_size: usize,
}

impl Default for Reranking {
    fn default() -> Self {
        Self {
            enabled: default_rerank_enabled(),
            model: default_reranker(),
            model_dir: String::new(),
            pool: default_rerank_pool(),
            device: Device::default(),
            timeout_ms: default_rerank_timeout_ms(),
            batch_size: default_rerank_batch_size(),
        }
    }
}

impl Reranking {
    /// Batch size after the environment override.
    pub fn effective_batch_size(&self) -> usize {
        match std::env::var("DEVCTX_RERANK_BATCH_SIZE") {
            Ok(v) => v
                .trim()
                .parse::<usize>()
                .ok()
                .filter(|n| *n > 0)
                .unwrap_or(self.batch_size.max(1)),
            Err(_) => self.batch_size.max(1),
        }
    }
}

fn default_true() -> bool {
    true
}

/// Reranking is opt-in: see [`Reranking::enabled`].
fn default_rerank_enabled() -> bool {
    false
}

/// Candidates shown to the cross-encoder by default.
fn default_rerank_pool() -> usize {
    40
}

fn default_reranker() -> String {
    "ms-marco".to_string()
}

fn default_rerank_timeout_ms() -> u64 {
    30_000
}

fn default_rerank_batch_size() -> usize {
    16
}

/// `summarization:` section.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Summarization {
    /// Provider: `extractive` (default), `openai`, `noop`.
    #[serde(default = "default_summarizer")]
    pub provider: String,
    /// Block non-local providers (privacy guard).
    #[serde(default = "default_true")]
    pub require_local: bool,
    /// Target summary length in tokens.
    #[serde(default = "default_target_tokens")]
    pub target_tokens: usize,
    /// Model id for API providers.
    #[serde(default = "default_summ_model")]
    pub model: String,
}

impl Default for Summarization {
    fn default() -> Self {
        Self {
            provider: default_summarizer(),
            require_local: true,
            target_tokens: default_target_tokens(),
            model: default_summ_model(),
        }
    }
}

fn default_summarizer() -> String {
    "extractive".to_string()
}

fn default_target_tokens() -> usize {
    200
}

fn default_summ_model() -> String {
    "gpt-4o-mini".to_string()
}

/// The full project configuration, mirroring `.devctx/config.yaml`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProjectConfig {
    /// `project:` section.
    #[serde(default)]
    pub project: Project,
    /// Directory holding DevCtxEngine state (DuckDB, caches). Empty => default.
    #[serde(default)]
    pub state_dir: String,
    /// UI / summary language.
    #[serde(default)]
    pub language: Language,
    /// `embeddings:` section.
    #[serde(default)]
    pub embeddings: Embeddings,
    /// `storage:` section.
    #[serde(default)]
    pub storage: Storage,
    /// `indexing:` section.
    #[serde(default)]
    pub indexing: Indexing,
    /// `search:` section.
    #[serde(default)]
    pub search: SearchCfg,
    /// `reranking:` section.
    #[serde(default)]
    pub reranking: Reranking,
    /// `summarization:` section.
    #[serde(default)]
    pub summarization: Summarization,
    /// `mcp:` section.
    #[serde(default)]
    pub mcp: McpCfg,
    /// `graph:` section — optional precise resolution of the symbol graph.
    #[serde(default)]
    pub graph: GraphCfg,
}

/// `graph:` section.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GraphCfg {
    /// SCIP indexes that upgrade heuristic call/reference edges after the
    /// link pass. Absent or empty: look for well-known `index.scip` files.
    #[serde(default)]
    pub scip: ScipCfg,
}

/// `graph.scip:` — optional, offline, compiler-grade edge resolution.
///
/// Default (`mode: auto`, no paths): if `index.scip`, `.devctx/index.scip` or
/// `.devctx/*.scip` exists, the next `index` imports it; if none exists, the
/// graph stays as the tree-sitter heuristics left it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScipCfg {
    /// `auto` (default): import when an index file is found. `off`: never.
    /// `on`: same as `auto`, and warn when no index is found.
    #[serde(default = "default_scip_mode")]
    pub mode: String,
    /// SCIP index paths, absolute or relative to the repository root. Empty:
    /// the well-known locations above.
    #[serde(default)]
    pub indexes: Vec<String>,
}

fn default_scip_mode() -> String {
    "auto".to_string()
}

impl Default for ScipCfg {
    fn default() -> Self {
        ScipCfg {
            mode: default_scip_mode(),
            indexes: Vec::new(),
        }
    }
}

impl ScipCfg {
    /// Whether SCIP import is allowed (`mode` is not `off`).
    pub fn enabled(&self) -> bool {
        match std::env::var("DEVCTX_SCIP") {
            Ok(v) => match v.trim().to_ascii_lowercase().as_str() {
                "0" | "false" | "off" | "no" => false,
                "1" | "true" | "on" | "yes" | "auto" => true,
                _ => !self.mode.eq_ignore_ascii_case("off"),
            },
            Err(_) => !self.mode.eq_ignore_ascii_case("off"),
        }
    }

    /// `mode: on` — warn when no index file is found.
    pub fn required(&self) -> bool {
        self.mode.eq_ignore_ascii_case("on")
    }
}

/// `mcp:` section: how the MCP server talks to the agent.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct McpCfg {
    /// Default tool output: `json` (default, historical) or `compact`
    /// (markdown/text). `DEVCTX_MCP_FORMAT` overrides it; a call's `format`
    /// overrides both.
    #[serde(default)]
    pub output: String,
}

impl McpCfg {
    /// `json` or `compact` after trimming; empty means `json`.
    pub fn output_format(&self) -> &str {
        let v = self.output.trim();
        if v.is_empty() {
            "json"
        } else {
            v
        }
    }
}

impl ProjectConfig {
    /// Parse a config from a YAML string.
    pub fn from_yaml(yaml: &str) -> std::result::Result<Self, serde_yaml::Error> {
        serde_yaml::from_str(yaml)
    }

    /// Load and parse the config at `path`.
    pub fn load(path: &Path) -> Result<Self> {
        let raw =
            std::fs::read_to_string(path).map_err(|e| Error::ConfigRead(path.to_path_buf(), e))?;
        let cfg = Self::from_yaml(&raw).map_err(|e| Error::ConfigParse(path.to_path_buf(), e))?;
        for w in cfg.search.warnings() {
            if first_warning(path, &w) {
                eprintln!("warning: {}: {w}", path.display());
            }
        }
        Ok(cfg)
    }

    /// Discover the config by walking up from `start_dir`, then load it.
    pub fn discover(start_dir: &Path) -> Result<(PathBuf, Self)> {
        let path = find_config_file(start_dir)
            .ok_or_else(|| Error::ConfigNotFound(start_dir.to_path_buf()))?;
        let cfg = Self::load(&path)?;
        Ok((path, cfg))
    }

    /// Resolve the effective DuckDB database file path.
    ///
    /// Priority: explicit `storage.db_path` > `{state_dir}/index.duckdb` >
    /// `.devctx/state/index.duckdb` relative to `project.path`.
    pub fn db_path(&self) -> PathBuf {
        if !self.storage.db_path.is_empty() {
            return PathBuf::from(&self.storage.db_path);
        }
        if !self.state_dir.is_empty() {
            return Path::new(&self.state_dir).join("index.duckdb");
        }
        let base = if self.project.path.is_empty() {
            PathBuf::from(".")
        } else {
            PathBuf::from(&self.project.path)
        };
        base.join(".devctx").join("state").join("index.duckdb")
    }
}

/// Whether this `(config, warning)` pair is new to this process (fixup H,
/// M-5). A long-lived process (the MCP server) loads every group member's
/// config on each selection, so a config warning printed on every load buried
/// stderr; it is said once per file and message.
fn first_warning(path: &Path, warning: &str) -> bool {
    static SEEN: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashSet<(PathBuf, String)>>,
    > = std::sync::OnceLock::new();
    SEEN.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert((path.to_path_buf(), warning.to_string()))
}

/// Walk up from `start_dir` looking for `.devctx/config.yaml`.
///
/// Returns the absolute path to the config file, or `None` if the filesystem
/// root is reached without finding one.
pub fn find_config_file(start_dir: &Path) -> Option<PathBuf> {
    let mut dir = std::fs::canonicalize(start_dir).unwrap_or_else(|_| start_dir.to_path_buf());
    loop {
        let candidate = dir.join(CONFIG_FILE_NAME);
        if candidate.is_file() {
            return Some(candidate);
        }
        let Some(parent) = dir.parent() else {
            // Nothing above: try the repository this might be a worktree of.
            return main_worktree(start_dir).and_then(|root| {
                let candidate = root.join(CONFIG_FILE_NAME);
                candidate.is_file().then_some(candidate)
            });
        };
        dir = parent.to_path_buf();
    }
}

/// The main worktree of the repository `dir` belongs to, when `dir` is a linked
/// worktree; `None` otherwise.
///
/// A linked worktree is the same repository checked out twice, so it must reach
/// the same index — a memory saved from it, and the code it indexes, belong to
/// one project. But `.devctx/` is not tracked in git, so walking up from a
/// worktree finds no config and the tool concludes there is no project, which
/// is how committing in a worktree came to index nothing at all.
///
/// `--git-common-dir` is what distinguishes them: in the main worktree it is
/// `.git`, and in a linked one it is an absolute path to the main worktree's
/// `.git`. Its parent is the root we want.
fn main_worktree(dir: &Path) -> Option<PathBuf> {
    let out = crate::clean_git_env(&mut std::process::Command::new("git"))
        .arg("-C")
        .arg(dir)
        .args(["rev-parse", "--git-common-dir"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let common = PathBuf::from(String::from_utf8_lossy(&out.stdout).trim().to_string());
    // Relative (`.git`) means this *is* the main worktree, and the walk above
    // already looked there.
    if common.is_relative() {
        return None;
    }
    common.parent().map(Path::to_path_buf)
}

/// `main` or `master`, whichever this repository actually has — the sensible
/// first entry for `indexing.branches`.
///
/// Returns `None` when neither exists, in which case the caller should fall
/// back to the checked-out branch rather than invent one: a repository whose
/// trunk is called `development` or `trunk` is not unusual, and writing a name
/// nothing matches would leave every search falling through to a branch that is
/// never indexed.
pub fn detect_default_branch(repo: &Path) -> Option<String> {
    for name in ["main", "master"] {
        let ok = crate::clean_git_env(&mut std::process::Command::new("git"))
            .arg("-C")
            .arg(repo)
            .args([
                "rev-parse",
                "--verify",
                "--quiet",
                &format!("refs/heads/{name}"),
            ])
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        if ok {
            return Some(name.to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixup H (M-5): a config warning is said once per file and message per
    /// process, however often the config is loaded.
    #[test]
    fn a_config_warning_is_said_once_per_file() {
        let a = Path::new("/nonexistent/fixup-h/a/.devctx/config.yaml");
        let b = Path::new("/nonexistent/fixup-h/b/.devctx/config.yaml");
        assert!(first_warning(a, "w1"));
        assert!(!first_warning(a, "w1"), "the second load must stay quiet");
        assert!(first_warning(a, "w2"), "another message is news");
        assert!(first_warning(b, "w1"), "another file is news");
    }

    /// The first entry is the default; an empty list keeps the old behaviour of
    /// following whatever is checked out, so an existing repository does not
    /// change meaning by upgrading.
    #[test]
    fn the_first_branch_is_the_default_and_empty_means_whatever_is_checked_out() {
        let none = Indexing::default();
        assert_eq!(none.default_branch(), None);
        assert!(none.tracks("anything"), "an unset list must not exclude");

        let set = Indexing {
            branches: vec!["main".into(), "development".into()],
            ..Default::default()
        };
        assert_eq!(set.default_branch(), Some("main"));
        assert!(set.tracks("development"));
        assert!(!set.tracks("feature/x"), "an untracked branch is prunable");
    }

    /// Parsed from YAML, since that is how anyone will actually set it.
    #[test]
    fn branches_round_trip_through_yaml() {
        let cfg = ProjectConfig::from_yaml(
            "project:\n  name: demo\n  path: /tmp/demo\nindexing:\n  branches:\n    - main\n    - qa\n",
        )
        .unwrap();
        assert_eq!(cfg.indexing.default_branch(), Some("main"));
        assert!(cfg.indexing.tracks("qa"));
    }

    #[test]
    fn auto_sync_defaults_on_and_round_trips_through_yaml() {
        let defaults = Indexing::default();
        assert!(defaults.auto_sync);
        assert_eq!(defaults.auto_sync_debounce_ms, 750);
        let cfg = ProjectConfig::from_yaml(
            "indexing:\n  auto_sync: false\n  auto_sync_debounce_ms: 200\n",
        )
        .unwrap();
        assert!(!cfg.indexing.auto_sync);
        assert_eq!(cfg.indexing.auto_sync_debounce_ms, 200);
    }

    #[test]
    fn mcp_output_defaults_to_json_and_round_trips() {
        let defaults = ProjectConfig::default();
        assert_eq!(defaults.mcp.output_format(), "json");
        let cfg = ProjectConfig::from_yaml("mcp:\n  output: compact\n").unwrap();
        assert_eq!(cfg.mcp.output_format(), "compact");
    }

    #[test]
    fn graph_scip_defaults_to_auto_and_round_trips() {
        let defaults = ProjectConfig::default();
        assert_eq!(defaults.graph.scip.mode, "auto");
        assert!(defaults.graph.scip.indexes.is_empty());
        assert!(defaults.graph.scip.enabled());
        let cfg = ProjectConfig::from_yaml(
            "graph:\n  scip:\n    mode: off\n    indexes: [\"index.scip\", \"ts/index.scip\"]\n",
        )
        .unwrap();
        assert_eq!(cfg.graph.scip.mode, "off");
        assert_eq!(cfg.graph.scip.indexes, ["index.scip", "ts/index.scip"]);
        assert!(!cfg.graph.scip.enabled());
    }

    /// A new project should start on the fast path. HNSW measured 84 ms → 49 ms
    /// on a 17k-vector store with recall@10 unchanged at 100%, so defaulting it
    /// off means every new repository is slower for no gain anyone chose.
    #[test]
    fn new_projects_default_to_an_indexed_store() {
        let s = Storage::default();
        assert!(s.hnsw, "HNSW should be on by default");
        assert_eq!(s.metric, "cosine", "the metric must name itself");

        // The serde path has to agree: a config written by hand may omit the
        // keys, and it would then disagree with one written by `init`.
        let parsed = ProjectConfig::from_yaml("{}").unwrap();
        assert!(parsed.storage.hnsw);
        assert_eq!(parsed.storage.metric, "cosine");
    }

    #[test]
    fn defaults_are_sensible() {
        let cfg = ProjectConfig::from_yaml("{}").unwrap();
        assert_eq!(cfg.embeddings.provider, "local");
        assert_eq!(cfg.embeddings.model, "minilm-l6");
        assert_eq!(cfg.embeddings.offline, Offline::Auto);
        assert_eq!(cfg.language, Language::En);
        assert!(cfg.indexing.exclude.is_empty());
        assert!(!cfg.reranking.enabled);
        assert_eq!(cfg.reranking.model, "ms-marco");
        assert_eq!(cfg.reranking.pool, 40);
        assert_eq!(cfg.reranking.timeout_ms, 30_000);
        assert_eq!(cfg.reranking.batch_size, 16);
    }

    #[test]
    fn device_defaults_to_cpu_and_parses_cuda() {
        let cfg = ProjectConfig::from_yaml("{}").unwrap();
        assert_eq!(cfg.embeddings.device, Device::Cpu);
        assert_eq!(cfg.reranking.device, Device::Cpu);

        let cfg =
            ProjectConfig::from_yaml("embeddings:\n  device: cuda\nreranking:\n  device: cuda\n")
                .unwrap();
        assert_eq!(cfg.embeddings.device, Device::Cuda);
        assert_eq!(cfg.reranking.device, Device::Cuda);
    }

    #[test]
    fn default_excludes_are_on_and_include_build_drops_only_build() {
        let cfg = ProjectConfig::from_yaml("{}").unwrap();
        assert!(cfg.indexing.default_excludes);
        let ex = cfg.indexing.effective_excludes();
        for p in ["node_modules/", "/target/", "dist/", "/build/"] {
            assert!(ex.iter().any(|e| e == p), "{p} missing from {ex:?}");
        }

        let cfg =
            ProjectConfig::from_yaml("indexing:\n  include_build: true\n  exclude: [\"x/\"]\n")
                .unwrap();
        let ex = cfg.indexing.effective_excludes();
        assert!(!ex.iter().any(|e| e.contains("build")));
        assert!(ex.iter().any(|e| e == "dist/"));
        assert_eq!(
            ex.last().map(String::as_str),
            Some("x/"),
            "user rules go last"
        );

        let cfg = ProjectConfig::from_yaml("indexing:\n  default_excludes: false\n").unwrap();
        assert!(cfg.indexing.effective_excludes().is_empty());
    }

    #[test]
    fn a_penalty_factor_above_one_is_warned_about() {
        let cfg = ProjectConfig::from_yaml("search:\n  penalty:\n    doc: 1.5\n").unwrap();
        let w = cfg.search.penalty.warnings();
        assert_eq!(w.len(), 1, "{w:?}");
        assert!(
            w[0].contains("search.penalty.doc") && w[0].contains("no"),
            "{w:?}"
        );
        assert!(crate::kind::KindPenalty::default().warnings().is_empty());
    }

    /// PLAN-009 TASK-010: `search.centrality_weight` has its default when
    /// absent (also with a `search:` section that only sets the penalty)
    /// and takes the configured value, `0` included.
    #[test]
    fn centrality_weight_defaults_and_parses() {
        // Off by default in 0.10.0 (review of TASK-010, MAJOR 1).
        assert_eq!(DEFAULT_CENTRALITY_WEIGHT, 0.0);
        let cfg = ProjectConfig::from_yaml("search:\n  penalty:\n    test: 0.3\n").unwrap();
        assert_eq!(cfg.search.centrality_weight, DEFAULT_CENTRALITY_WEIGHT);
        assert_eq!(
            ProjectConfig::default().search.centrality_weight,
            DEFAULT_CENTRALITY_WEIGHT
        );
        let cfg = ProjectConfig::from_yaml("search:\n  centrality_weight: 0\n").unwrap();
        assert_eq!(cfg.search.centrality_weight, 0.0);
        let cfg = ProjectConfig::from_yaml("search:\n  centrality_weight: 0.15\n").unwrap();
        assert_eq!(cfg.search.centrality_weight, 0.15);
    }

    /// Review of TASK-010, MINOR 4: a weight that is not a number, is
    /// negative or above 1 is warned about and used as 0 (not finite,
    /// negative) or 1.
    #[test]
    fn a_centrality_weight_out_of_range_is_bounded_and_warned_about() {
        for (yaml, used) in [
            (".nan", 0.0),
            (".inf", 0.0),
            ("-0.5", 0.0),
            ("50", 1.0),
            ("0.3", 0.3),
            ("0", 0.0),
        ] {
            let cfg = ProjectConfig::from_yaml(&format!("search:\n  centrality_weight: {yaml}\n"))
                .unwrap();
            assert_eq!(cfg.search.centrality(), used, "{yaml}");
            let warned = !cfg.search.warnings().is_empty();
            assert_eq!(warned, !matches!(yaml, "0.3" | "0"), "{yaml}");
        }
    }

    #[test]
    fn search_penalty_parses_with_per_kind_defaults() {
        let cfg = ProjectConfig::from_yaml("search:\n  penalty:\n    test: 0.3\n").unwrap();
        assert_eq!(cfg.search.penalty.test, 0.3);
        assert_eq!(cfg.search.penalty.doc, 0.6);
        let cfg = ProjectConfig::from_yaml("{}").unwrap();
        assert_eq!(cfg.search.penalty.config, 0.6);
    }

    #[test]
    fn parses_a_full_config() {
        let yaml = r#"
project:
  name: myproj
  path: /home/u/myproj
state_dir: /home/u/myproj/.devctx/state
language: es
embeddings:
  provider: local
  model: ml-granite
  offline: "true"
storage:
  db_path: /tmp/custom.duckdb
indexing:
  exclude:
    - "target/**"
    - "*.log"
"#;
        let cfg = ProjectConfig::from_yaml(yaml).unwrap();
        assert_eq!(cfg.project.name, "myproj");
        assert_eq!(cfg.language, Language::Es);
        assert_eq!(cfg.embeddings.model, "ml-granite");
        assert_eq!(cfg.embeddings.offline, Offline::True);
        assert_eq!(cfg.db_path(), PathBuf::from("/tmp/custom.duckdb"));
        assert_eq!(cfg.indexing.exclude.len(), 2);
    }

    #[test]
    fn db_path_falls_back_to_state_dir() {
        let cfg = ProjectConfig {
            state_dir: "/var/state".to_string(),
            ..Default::default()
        };
        assert_eq!(cfg.db_path(), PathBuf::from("/var/state/index.duckdb"));
    }

    #[test]
    fn db_path_falls_back_to_project_path() {
        let cfg = ProjectConfig {
            project: Project {
                path: "/home/u/proj".to_string(),
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            cfg.db_path(),
            PathBuf::from("/home/u/proj/.devctx/state/index.duckdb")
        );
    }
}

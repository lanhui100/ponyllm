//! Routing Groups (nested groups with cycle detection + `AutoStandIn`) and
//! System One Intent Classification Routing (Item 5 / P1).

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

/// Maximum recursion depth when expanding nested `group:<name>` references.
pub const MAX_ROUTING_GROUP_DEPTH: usize = 8;

/// Prefix denoting a nested reference to another routing group.
pub const GROUP_TARGET_PREFIX: &str = "group:";

/// Selection strategy for targets inside a routing group.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoutingGroupStrategy {
    /// Try targets strictly in declared order (priority failover).
    #[default]
    Priority,
    /// Rotate starting target across requests via an atomic per-group counter.
    RoundRobin,
    /// Weighted round-robin rotation proportional to each target's `weight`.
    Weighted,
}

/// One entry inside a `RoutingGroupSpec`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingGroupTarget {
    /// Target identifier: `"provider/model"`, bare `"model"`, or `"group:<nested_group>"`.
    pub target: String,
    /// Relative weight used when `strategy = "weighted"` (clamped to >= 1).
    #[serde(default = "default_target_weight")]
    pub weight: u32,
    /// Toggle target without deleting it from config.
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_target_weight() -> u32 {
    1
}

fn default_true() -> bool {
    true
}

fn default_group_cooldown_secs() -> u64 {
    90
}

fn is_false(b: &bool) -> bool {
    !*b
}

/// Declarative routing group (`[[gateway.routing_groups]]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RoutingGroupSpec {
    /// Client-visible virtual model name (e.g. `"coding-tier"`, `"gold-pool"`).
    pub name: String,
    /// Ordering strategy for targets in this group.
    #[serde(default)]
    pub strategy: RoutingGroupStrategy,
    /// When `true`, if all explicit targets are unavailable/exhausted/paused,
    /// transparently fall back to `auto` smart-routing stand-in candidates.
    #[serde(default, skip_serializing_if = "is_false")]
    pub auto_stand_in: bool,
    /// Optional stand-in model list used when `auto_stand_in = true`
    /// (falls back to `gateway.auto_models` when empty).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub stand_in_models: Vec<String>,
    /// Cooldown in seconds applied to failed entries (default 90s).
    #[serde(default = "default_group_cooldown_secs")]
    pub cooldown_secs: u64,
    /// Ordered list of physical models or nested `"group:<name>"` references.
    /// Placed last so `toml = "0.8"` serializes all scalars before table arrays.
    #[serde(default)]
    pub targets: Vec<RoutingGroupTarget>,
}

/// Validation errors for routing group definitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RoutingGroupError {
    EmptyName,
    DuplicateName(String),
    CycleDetected(Vec<String>),
    MaxDepthExceeded(String),
    UnknownNestedGroup { parent: String, missing: String },
}

impl std::fmt::Display for RoutingGroupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyName => write!(f, "routing group name must not be empty"),
            Self::DuplicateName(n) => write!(f, "duplicate routing group name '{n}'"),
            Self::CycleDetected(path) => {
                write!(f, "routing group cycle detected: {}", path.join(" -> "))
            }
            Self::MaxDepthExceeded(n) => {
                write!(
                    f,
                    "routing group '{n}' exceeds max nesting depth ({MAX_ROUTING_GROUP_DEPTH})"
                )
            }
            Self::UnknownNestedGroup { parent, missing } => {
                write!(
                    f,
                    "routing group '{parent}' references unknown nested group '{missing}'"
                )
            }
        }
    }
}

impl std::error::Error for RoutingGroupError {}

/// Runtime state for stateful group strategies (`RoundRobin` / `Weighted`).
#[derive(Debug, Default)]
pub struct RoutingGroupRuntime {
    counters: DashMap<String, AtomicUsize>,
}

impl RoutingGroupRuntime {
    pub fn new() -> Self {
        Self {
            counters: DashMap::new(),
        }
    }

    fn next_tick(&self, group_name_lower: &str) -> usize {
        if let Some(counter) = self.counters.get(group_name_lower) {
            return counter.fetch_add(1, Ordering::Relaxed);
        }
        let entry = self
            .counters
            .entry(group_name_lower.to_string())
            .or_insert_with(|| AtomicUsize::new(0));
        entry.fetch_add(1, Ordering::Relaxed)
    }

    /// Evict counters for groups removed during config hot-reload.
    pub fn prune_except(&self, active_lower_names: &HashSet<String>) {
        self.counters.retain(|k, _| active_lower_names.contains(k));
    }
}

/// Flattened, cycle-safe expansion result for a routing group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpandedRoutingGroup {
    /// Ordered, deduplicated physical target specs (`"provider/model"` or `"model"`).
    pub targets: Vec<String>,
    /// True if this group or any visited nested group enables `auto_stand_in`.
    pub auto_stand_in: bool,
    /// Merged stand-in models (root group takes precedence).
    pub stand_in_models: Vec<String>,
}

/// Validate all routing groups for duplicate names, missing nested references,
/// cycles, and excessive nesting depth.
pub fn validate_routing_groups(groups: &[RoutingGroupSpec]) -> Result<(), RoutingGroupError> {
    let mut by_name: HashMap<String, &RoutingGroupSpec> = HashMap::new();
    for g in groups {
        let key = g.name.trim().to_ascii_lowercase();
        if key.is_empty() {
            return Err(RoutingGroupError::EmptyName);
        }
        if by_name.insert(key.clone(), g).is_some() {
            return Err(RoutingGroupError::DuplicateName(g.name.clone()));
        }
    }

    let mut done = HashSet::new();
    for g in groups {
        let mut stack = Vec::new();
        validate_dfs(g, &by_name, &mut stack, &mut done)?;
    }
    Ok(())
}

fn validate_dfs(
    group: &RoutingGroupSpec,
    by_name: &HashMap<String, &RoutingGroupSpec>,
    stack: &mut Vec<String>,
    done: &mut HashSet<String>,
) -> Result<(), RoutingGroupError> {
    let key = group.name.trim().to_ascii_lowercase();
    if let Some(pos) = stack.iter().position(|s| s == &key) {
        let mut cycle = stack[pos..].to_vec();
        cycle.push(key);
        return Err(RoutingGroupError::CycleDetected(cycle));
    }
    if stack.len() >= MAX_ROUTING_GROUP_DEPTH {
        return Err(RoutingGroupError::MaxDepthExceeded(group.name.clone()));
    }
    if done.contains(&key) {
        return Ok(());
    }
    stack.push(key.clone());
    for t in &group.targets {
        if !t.enabled {
            continue;
        }
        let raw = t.target.trim();
        if let Some(child_name) = raw.strip_prefix(GROUP_TARGET_PREFIX) {
            let child_key = child_name.trim().to_ascii_lowercase();
            let Some(child) = by_name.get(&child_key) else {
                return Err(RoutingGroupError::UnknownNestedGroup {
                    parent: group.name.clone(),
                    missing: child_name.trim().to_string(),
                });
            };
            validate_dfs(child, by_name, stack, done)?;
        }
    }
    stack.pop();
    done.insert(key);
    Ok(())
}

/// Expand a named routing group (recursively resolving nested `group:<name>`
/// entries with cycle protection and applying `Priority`/`RoundRobin`/`Weighted`
/// ordering).
pub fn expand_routing_group(
    group_name: &str,
    groups: &[RoutingGroupSpec],
    runtime: &RoutingGroupRuntime,
) -> Option<ExpandedRoutingGroup> {
    let by_name: HashMap<String, &RoutingGroupSpec> = groups
        .iter()
        .map(|g| (g.name.trim().to_ascii_lowercase(), g))
        .collect();
    let root_key = group_name.trim().to_ascii_lowercase();
    let root = by_name.get(&root_key)?;

    let mut visited = HashSet::new();
    let mut out_targets = Vec::new();
    let mut seen_targets = HashSet::new();
    let mut auto_stand_in = false;
    let mut stand_in_models = Vec::new();

    expand_recursive(
        root,
        &by_name,
        runtime,
        0,
        &mut visited,
        &mut out_targets,
        &mut seen_targets,
        &mut auto_stand_in,
        &mut stand_in_models,
    );

    Some(ExpandedRoutingGroup {
        targets: out_targets,
        auto_stand_in,
        stand_in_models,
    })
}

#[allow(clippy::too_many_arguments)]
fn expand_recursive(
    group: &RoutingGroupSpec,
    by_name: &HashMap<String, &RoutingGroupSpec>,
    runtime: &RoutingGroupRuntime,
    depth: usize,
    visited: &mut HashSet<String>,
    out_targets: &mut Vec<String>,
    seen_targets: &mut HashSet<String>,
    auto_stand_in: &mut bool,
    stand_in_models: &mut Vec<String>,
) {
    let key = group.name.trim().to_ascii_lowercase();
    if depth >= MAX_ROUTING_GROUP_DEPTH || !visited.insert(key.clone()) {
        tracing::warn!(
            group = %group.name,
            depth,
            "Skipping cyclic or overly deep routing group reference"
        );
        return;
    }

    if group.auto_stand_in {
        *auto_stand_in = true;
    }
    for m in &group.stand_in_models {
        let trimmed = m.trim();
        if !trimmed.is_empty() && !stand_in_models.iter().any(|x| x == trimmed) {
            stand_in_models.push(trimmed.to_string());
        }
    }

    let enabled: Vec<&RoutingGroupTarget> = group
        .targets
        .iter()
        .filter(|t| t.enabled && !t.target.trim().is_empty())
        .collect();
    if enabled.is_empty() {
        visited.remove(&key);
        return;
    }

    let ordered = order_targets_for_strategy(&key, group.strategy, &enabled, runtime);
    for t in ordered {
        let raw = t.target.trim();
        if let Some(child_name) = raw.strip_prefix(GROUP_TARGET_PREFIX) {
            let child_key = child_name.trim().to_ascii_lowercase();
            if let Some(child) = by_name.get(&child_key) {
                expand_recursive(
                    child,
                    by_name,
                    runtime,
                    depth + 1,
                    visited,
                    out_targets,
                    seen_targets,
                    auto_stand_in,
                    stand_in_models,
                );
            } else {
                tracing::warn!(
                    group = %group.name,
                    missing = %child_name,
                    "Nested routing group not found; skipping"
                );
            }
        } else if seen_targets.insert(raw.to_string()) {
            out_targets.push(raw.to_string());
        }
    }

    visited.remove(&key);
}

fn order_targets_for_strategy<'a>(
    group_key: &str,
    strategy: RoutingGroupStrategy,
    enabled: &[&'a RoutingGroupTarget],
    runtime: &RoutingGroupRuntime,
) -> Vec<&'a RoutingGroupTarget> {
    if enabled.len() <= 1 {
        return enabled.to_vec();
    }
    match strategy {
        RoutingGroupStrategy::Priority => enabled.to_vec(),
        RoutingGroupStrategy::RoundRobin => {
            let start = runtime.next_tick(group_key) % enabled.len();
            let mut out = Vec::with_capacity(enabled.len());
            for i in 0..enabled.len() {
                out.push(enabled[(start + i) % enabled.len()]);
            }
            out
        }
        RoutingGroupStrategy::Weighted => {
            // Smooth weighted selection: pick primary target proportional to weight,
            // then append remaining targets in descending weight order for failover.
            let total_weight: u128 = enabled.iter().map(|t| (t.weight.max(1)) as u128).sum();
            let slot = (runtime.next_tick(group_key) as u128) % total_weight.max(1);
            let mut acc = 0u128;
            let mut primary_idx = 0usize;
            for (idx, t) in enabled.iter().enumerate() {
                acc += t.weight.max(1) as u128;
                if slot < acc {
                    primary_idx = idx;
                    break;
                }
            }
            let mut out = Vec::with_capacity(enabled.len());
            out.push(enabled[primary_idx]);
            let mut rest: Vec<(usize, &'a RoutingGroupTarget)> = enabled
                .iter()
                .enumerate()
                .filter(|(idx, _)| *idx != primary_idx)
                .map(|(idx, t)| (idx, *t))
                .collect();
            rest.sort_by(|a, b| b.1.weight.cmp(&a.1.weight).then_with(|| a.0.cmp(&b.0)));
            out.extend(rest.into_iter().map(|(_, t)| t));
            out
        }
    }
}

// ============================================================================
// System One Intent Classification Routing
// ============================================================================

/// Intent classification execution mode (`[gateway.intent_routing]`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum IntentClassifierMode {
    /// Zero-latency local System One heuristic classifier only.
    #[default]
    Heuristic,
    /// Local System One heuristics first, escalating to `classifier_model` when ambiguous.
    Hybrid,
    /// Always invoke `classifier_model` (falling back to heuristics on timeout/error).
    Llm,
}

/// One intent-to-target routing rule (`[[gateway.intent_routing.rules]]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IntentRule {
    /// Intent label, e.g. `"coding"`, `"reasoning"`, `"translation"`, `"summarization"`, `"quick_qa"`.
    pub intent: String,
    /// Target model name, `"provider/model"`, or routing group name.
    pub target: String,
    /// Optional custom case-insensitive keywords that trigger this intent.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keywords: Vec<String>,
    /// Optional minimum prompt character length to qualify for this rule.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_prompt_chars: Option<usize>,
}

fn default_intent_trigger_models() -> Vec<String> {
    vec!["auto".to_string(), "intent".to_string()]
}

fn default_classifier_timeout_ms() -> u64 {
    800
}

/// Declarative System One intent-classification routing config (`[gateway.intent_routing]`).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct IntentRoutingConfig {
    /// Enable intent classification routing (default: false).
    #[serde(default)]
    pub enabled: bool,
    /// Classification mode (`heuristic` | `hybrid` | `llm`).
    #[serde(default)]
    pub mode: IntentClassifierMode,
    /// Virtual model names that trigger intent classification (default `["auto", "intent"]`).
    #[serde(default = "default_intent_trigger_models")]
    pub trigger_models: Vec<String>,
    /// Optional fast System One LLM model used in `hybrid`/`llm` mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier_model: Option<String>,
    /// Strict timeout for the System One classifier call (default 800ms, Fail-Open).
    #[serde(default = "default_classifier_timeout_ms")]
    pub classifier_timeout_ms: u64,
    /// Optional fallback target (model or routing group) when no intent rule matches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_target: Option<String>,
    /// Ordered intent routing rules. Placed last for `toml = "0.8"` compatibility.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rules: Vec<IntentRule>,
}

impl Default for IntentRoutingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            mode: IntentClassifierMode::Heuristic,
            trigger_models: default_intent_trigger_models(),
            classifier_model: None,
            classifier_timeout_ms: default_classifier_timeout_ms(),
            rules: Vec::new(),
            fallback_target: None,
        }
    }
}

impl IntentRoutingConfig {
    pub fn is_default(&self) -> bool {
        !self.enabled
            && self.mode == IntentClassifierMode::Heuristic
            && self.trigger_models == default_intent_trigger_models()
            && self.classifier_model.is_none()
            && self.classifier_timeout_ms == default_classifier_timeout_ms()
            && self.rules.is_empty()
            && self.fallback_target.is_none()
    }

    pub fn matches_trigger_model(&self, model: &str) -> bool {
        if !self.enabled {
            return false;
        }
        let m = model.trim();
        self.trigger_models
            .iter()
            .any(|t| t.trim().eq_ignore_ascii_case(m))
    }
}

/// Output of System One intent classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntentClassification {
    pub intent: String,
    pub target: String,
    /// Confidence score in `0..=100`.
    pub confidence: u8,
}

fn builtin_cues_for_intent(intent_lower: &str) -> &'static [&'static str] {
    match intent_lower {
        "coding" | "code" => &[
            "```",
            "fn ",
            "def ",
            "class ",
            "impl ",
            "async fn",
            "function ",
            "select ",
            "traceback",
            "stack trace",
            "compile error",
            "refactor",
            "debug",
            "rust",
            "python",
            "typescript",
            "写代码",
            "代码",
            "重构",
            "报错",
        ],
        "reasoning" | "math" => &[
            "prove ",
            "proof",
            "derive ",
            "theorem",
            "step by step",
            "time complexity",
            "big-o",
            "integral",
            "equation",
            "证明",
            "推导",
            "逻辑推理",
            "复杂度",
        ],
        "translation" | "translate" => &[
            "translate ",
            "translation",
            "翻译",
            "译成",
            "译为",
            "in english",
            "into chinese",
        ],
        "summarization" | "summary" => &[
            "summarize",
            "summary",
            "tl;dr",
            "tldr",
            "key takeaways",
            "总结",
            "摘要",
            "概括",
        ],
        "creative" | "writing" => &[
            "write a story",
            "poem",
            "novel",
            "screenplay",
            "creative writing",
            "写一首诗",
            "写故事",
            "小说",
        ],
        _ => &[],
    }
}

/// Fast, zero-latency System One heuristic intent classifier.
pub fn classify_prompt_heuristic(
    prompt: &str,
    cfg: &IntentRoutingConfig,
) -> Option<IntentClassification> {
    if !cfg.enabled || cfg.rules.is_empty() {
        return None;
    }
    let prompt_chars = prompt.chars().count();
    let lower = prompt.to_ascii_lowercase();

    let mut best: Option<(usize, IntentClassification)> = None;
    for (idx, rule) in cfg.rules.iter().enumerate() {
        if rule.target.trim().is_empty() {
            continue;
        }
        if let Some(min_len) = rule.min_prompt_chars {
            if prompt_chars < min_len {
                continue;
            }
        }
        let intent_lower = rule.intent.trim().to_ascii_lowercase();
        let mut hits = 0usize;

        // Custom keywords carry higher weight (2 pts each)
        for kw in &rule.keywords {
            let k = kw.trim().to_ascii_lowercase();
            if !k.is_empty() && (lower.contains(&k) || prompt.contains(kw.trim())) {
                hits += 2;
            }
        }
        // Built-in System One cues (1 pt each)
        for cue in builtin_cues_for_intent(&intent_lower) {
            if lower.contains(cue) || prompt.contains(cue) {
                hits += 1;
            }
        }
        // Pure length-triggered rule (no keywords & no builtin cues, only `min_prompt_chars`)
        if hits == 0
            && rule.min_prompt_chars.is_some()
            && rule.keywords.is_empty()
            && builtin_cues_for_intent(&intent_lower).is_empty()
        {
            hits = 1;
        }

        if hits > 0 {
            let confidence = ((hits * 35).min(95)) as u8;
            let cand = IntentClassification {
                intent: rule.intent.clone(),
                target: rule.target.trim().to_string(),
                confidence,
            };
            let is_better = match &best {
                None => true,
                Some((best_hits, best_cls)) => {
                    hits > *best_hits
                        || (hits == *best_hits && cand.confidence > best_cls.confidence)
                }
            };
            if is_better {
                best = Some((hits, cand));
            }
            let _ = idx;
        }
    }

    if let Some((_, cls)) = best {
        return Some(cls);
    }

    cfg.fallback_target
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|target| IntentClassification {
            intent: "fallback".to_string(),
            target: target.to_string(),
            confidence: 50,
        })
}

/// Build a minimal System One LLM classification prompt (used when `mode` is
/// `Hybrid`/`Llm` and a fast `classifier_model` is configured).
pub fn build_system_one_classifier_prompt(prompt: &str, cfg: &IntentRoutingConfig) -> String {
    let labels: Vec<&str> = cfg.rules.iter().map(|r| r.intent.trim()).collect();
    let snippet: String = prompt.chars().take(600).collect();
    format!(
        "Classify the user request into exactly ONE label from [{}]. Reply with ONLY the label.\n\nUser request:\n{}",
        labels.join(", "),
        snippet
    )
}

/// Parse the label returned by a System One classifier model and map it back to
/// the matching `IntentRule`.
pub fn parse_system_one_intent_label(
    raw_output: &str,
    cfg: &IntentRoutingConfig,
) -> Option<IntentClassification> {
    let cleaned = raw_output
        .trim()
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '_' && c != '-')
        .to_ascii_lowercase();
    for rule in &cfg.rules {
        if rule.intent.trim().eq_ignore_ascii_case(&cleaned) {
            return Some(IntentClassification {
                intent: rule.intent.clone(),
                target: rule.target.trim().to_string(),
                confidence: 90,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_groups() -> Vec<RoutingGroupSpec> {
        vec![
            RoutingGroupSpec {
                name: "leaf-code".into(),
                strategy: RoutingGroupStrategy::RoundRobin,
                targets: vec![
                    RoutingGroupTarget {
                        target: "p1/coder-a".into(),
                        weight: 1,
                        enabled: true,
                    },
                    RoutingGroupTarget {
                        target: "p2/coder-b".into(),
                        weight: 1,
                        enabled: true,
                    },
                ],
                auto_stand_in: false,
                stand_in_models: vec![],
                cooldown_secs: 90,
            },
            RoutingGroupSpec {
                name: "tier-gold".into(),
                strategy: RoutingGroupStrategy::Priority,
                targets: vec![
                    RoutingGroupTarget {
                        target: "group:leaf-code".into(),
                        weight: 1,
                        enabled: true,
                    },
                    RoutingGroupTarget {
                        target: "p3/backup-pro".into(),
                        weight: 1,
                        enabled: true,
                    },
                ],
                auto_stand_in: true,
                stand_in_models: vec!["standin-flash".into()],
                cooldown_secs: 90,
            },
        ]
    }

    #[test]
    fn test_nested_group_expansion_and_round_robin() {
        let groups = sample_groups();
        assert!(validate_routing_groups(&groups).is_ok());

        let rt = RoutingGroupRuntime::new();
        let e1 = expand_routing_group("tier-gold", &groups, &rt).unwrap();
        let e2 = expand_routing_group("tier-gold", &groups, &rt).unwrap();

        assert!(e1.auto_stand_in);
        assert_eq!(e1.stand_in_models, vec!["standin-flash"]);
        assert_eq!(e1.targets, vec!["p1/coder-a", "p2/coder-b", "p3/backup-pro"]);
        // Second call rotates leaf-code via RoundRobin while keeping p3/backup-pro last
        assert_eq!(e2.targets, vec!["p2/coder-b", "p1/coder-a", "p3/backup-pro"]);
    }

    #[test]
    fn test_cycle_detection_and_runtime_safety() {
        let cyclic = vec![
            RoutingGroupSpec {
                name: "g1".into(),
                strategy: RoutingGroupStrategy::Priority,
                targets: vec![RoutingGroupTarget {
                    target: "group:g2".into(),
                    weight: 1,
                    enabled: true,
                }],
                auto_stand_in: false,
                stand_in_models: vec![],
                cooldown_secs: 90,
            },
            RoutingGroupSpec {
                name: "g2".into(),
                strategy: RoutingGroupStrategy::Priority,
                targets: vec![
                    RoutingGroupTarget {
                        target: "group:g1".into(),
                        weight: 1,
                        enabled: true,
                    },
                    RoutingGroupTarget {
                        target: "p1/safe-model".into(),
                        weight: 1,
                        enabled: true,
                    },
                ],
                auto_stand_in: false,
                stand_in_models: vec![],
                cooldown_secs: 90,
            },
        ];
        assert!(matches!(
            validate_routing_groups(&cyclic),
            Err(RoutingGroupError::CycleDetected(_))
        ));
        // Even if loaded unvalidated, runtime expansion terminates safely without stack overflow
        let rt = RoutingGroupRuntime::new();
        let expanded = expand_routing_group("g1", &cyclic, &rt).unwrap();
        assert_eq!(expanded.targets, vec!["p1/safe-model"]);
    }

    #[test]
    fn test_system_one_heuristic_intent_classification() {
        let cfg = IntentRoutingConfig {
            enabled: true,
            mode: IntentClassifierMode::Heuristic,
            trigger_models: vec!["auto".into(), "intent".into()],
            classifier_model: None,
            classifier_timeout_ms: 800,
            rules: vec![
                IntentRule {
                    intent: "coding".into(),
                    target: "tier-gold".into(),
                    keywords: vec!["cargo".into()],
                    min_prompt_chars: None,
                },
                IntentRule {
                    intent: "translation".into(),
                    target: "p2/fast-translate".into(),
                    keywords: vec![],
                    min_prompt_chars: None,
                },
            ],
            fallback_target: Some("p3/general".into()),
        };

        let c1 = classify_prompt_heuristic("Fix this Rust `async fn main()` compile error", &cfg)
            .unwrap();
        assert_eq!(c1.intent, "coding");
        assert_eq!(c1.target, "tier-gold");

        let c2 = classify_prompt_heuristic("请把这段话翻译成英文", &cfg).unwrap();
        assert_eq!(c2.intent, "translation");
        assert_eq!(c2.target, "p2/fast-translate");

        let c3 = classify_prompt_heuristic("Hello, how are you?", &cfg).unwrap();
        assert_eq!(c3.intent, "fallback");
        assert_eq!(c3.target, "p3/general");
    }
}

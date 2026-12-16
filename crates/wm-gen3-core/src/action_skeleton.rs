//! Action Skeleton & Speculative AST Streaming.
//!
//! Replaces conversational text planning with structured, unpopulated Abstract Syntax Tree
//! skeletons. Enables concurrent syntax, typing, and invariant validation in microseconds
//! before an agent generates full code blocks or conversational chatter.

use serde::{Deserialize, Serialize};
use std::time::Instant;
use uuid::Uuid;

/// Target language for an action skeleton.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SkeletonLanguage {
    Rust,
    Python,
    TypeScript,
    Toml,
    Markdown,
}

/// The mutation operation type on the target AST node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AstActionType {
    AddImport,
    AddFunction,
    ModifySignature,
    WrapBlock,
    ReplaceSymbol,
}

/// A discrete AST modification specification within an action skeleton.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AstDelta {
    /// Scope path inside the AST hierarchy (e.g. "class:WhiteboardHandler", "fn:do_GET").
    pub scope_path: String,
    /// Name of the symbol being modified or added.
    pub target_symbol: String,
    /// Type of AST mutation.
    pub action_type: AstActionType,
    /// Any new import statements required by this mutation.
    pub new_imports: Vec<String>,
    /// The structural signature delta (e.g. "def get_rooms(self) -> dict:").
    pub signature_delta: String,
    /// Pre-condition invariants that must hold before application.
    pub pre_invariants: Vec<String>,
    /// Post-condition invariants that must hold after application.
    pub post_invariants: Vec<String>,
}

/// Classification of action reversibility (`Revisable by Design` / `SafeActBench` / `STEPGATE`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "class", rename_all = "snake_case")]
pub enum ReversibilityClass {
    /// Purely observational / read-only; zero external state mutation.
    ReadOnly,
    /// Repeated execution yields the same state as single execution (`LIMBO`).
    Idempotent,
    /// Can be undone deterministically via a compensating skeleton or snapshot (`DeltaBox`).
    Reversible { compensating_action: String },
    /// External side effects can be mitigated but not byte-identically undone.
    Compensable { mitigation_plan: String },
    /// Cannot be undone once executed (e.g., external transmission, destructive overwrite).
    Irreversible,
}

impl Default for ReversibilityClass {
    fn default() -> Self {
        Self::Reversible {
            compensating_action: "git checkout -- <target_file>".into(),
        }
    }
}

impl ReversibilityClass {
    /// Minimum required calibrated confidence before executing an action of this class (`SafeActBench`).
    #[must_use]
    pub const fn required_confidence_floor(&self) -> f64 {
        match self {
            Self::ReadOnly => 0.50,
            Self::Idempotent => 0.65,
            Self::Reversible { .. } => 0.75,
            Self::Compensable { .. } => 0.85,
            Self::Irreversible => 0.95,
        }
    }

    /// True if this action class can be automatically rolled back without human intervention.
    #[must_use]
    pub const fn is_automatically_reversible(&self) -> bool {
        matches!(
            self,
            Self::ReadOnly | Self::Idempotent | Self::Reversible { .. }
        )
    }

    /// True if this action class is safe to auto-retry on transient faults (`ReadOnly` / `Idempotent`).
    #[must_use]
    pub const fn is_automatically_retryable(&self) -> bool {
        matches!(self, Self::ReadOnly | Self::Idempotent)
    }
}

pub use crate::edg::{
    EdgExecutionResult, EdgExecutor, EdgGraph, EdgNode, FallbackEvent, FaultClass, GdrCache,
    McpInjectorGuard, PublicGuard, PublicGuardKind, SubstitutionCertificate,
    verify_certificate_chain,
};

/// Per-action escalation verdict (`STEPGATE`: escalate uncertain individual actions, not entire tasks).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StepGateEscalationDecision {
    pub task_id: Uuid,
    pub target_file: String,
    pub reversibility: ReversibilityClass,
    pub observed_confidence: f64,
    pub required_floor: f64,
    pub escalate_step: bool,
    pub reason: String,
}

/// A structured action skeleton transmitted between agents.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ActionSkeleton {
    /// Unique task identifier associated with this skeleton.
    pub task_id: Uuid,
    /// Target file path relative to workspace root.
    pub target_file: String,
    /// Target programming or markup language.
    pub language: SkeletonLanguage,
    /// Ordered list of AST mutation deltas.
    pub deltas: Vec<AstDelta>,
    /// Estimated token cost if this were expanded to full conversational prose.
    pub estimated_chat_token_cost: usize,
    /// Action reversibility classification (`Revisable by Design`).
    #[serde(default)]
    pub reversibility: ReversibilityClass,
}

/// The diagnostic result of speculative AST validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkeletonValidationResult {
    /// Whether the skeleton is structurally valid and non-conflicting.
    pub is_valid: bool,
    /// Identified symbol or invariant conflicts.
    pub conflicts: Vec<String>,
    /// Diagnostic warnings (e.g. duplicate imports, missing pre-conditions).
    pub warnings: Vec<String>,
    /// Microseconds taken to execute speculative validation.
    pub validation_duration_micros: u64,
}

impl ActionSkeleton {
    /// Creates a new action skeleton.
    pub fn new(
        task_id: Uuid,
        target_file: impl Into<String>,
        language: SkeletonLanguage,
        deltas: Vec<AstDelta>,
    ) -> Self {
        // Roughly 150 tokens per delta if described in conversational prose
        let estimated_chat_token_cost = deltas.len() * 150 + 200;
        let target_file = target_file.into();
        let reversibility = ReversibilityClass::Reversible {
            compensating_action: format!("git checkout -- {target_file}"),
        };
        Self {
            task_id,
            target_file,
            language,
            deltas,
            estimated_chat_token_cost,
            reversibility,
        }
    }

    /// Builder helper to attach an explicit [`ReversibilityClass`].
    #[must_use]
    pub fn with_reversibility(mut self, reversibility: ReversibilityClass) -> Self {
        self.reversibility = reversibility;
        self
    }

    /// Mint an AST action skeleton for dynamically binding a hostile subnet to the Citadel cognitive tarpit (`skel-defend-tarpit`).
    #[must_use]
    pub fn defend_tarpit(task_id: Uuid, hostile_cidr: &str) -> Self {
        let clean_subnet = hostile_cidr.replace(['.', '/', ':'], "_");
        let delta = AstDelta {
            scope_path: "module:citadel_tarpit".into(),
            target_symbol: format!("throttle_{clean_subnet}"),
            action_type: AstActionType::AddFunction,
            new_imports: vec!["from citadel import ActiveDefenseTarpit".into()],
            signature_delta: format!("def throttle_{clean_subnet}(client_socket) -> None:"),
            pre_invariants: vec!["ActiveDefenseTarpit".into()],
            post_invariants: vec!["tarpit_bound = True".into()],
        };
        Self::new(
            task_id,
            "security/citadel_defense.py",
            SkeletonLanguage::Python,
            vec![delta],
        )
        .with_reversibility(ReversibilityClass::Reversible {
            compensating_action: format!("unbind_subnet('{hostile_cidr}')"),
        })
    }

    /// Mint an AST action skeleton for rate limiting an API route under heavy scan (`skel-envoy-rate-limit`).
    #[must_use]
    pub fn envoy_rate_limit(task_id: Uuid, route_pattern: &str, _rps: u32) -> Self {
        let clean_route = route_pattern
            .replace('/', "_")
            .trim_start_matches('_')
            .to_string();
        let delta = AstDelta {
            scope_path: "router:ingress_limiter".into(),
            target_symbol: format!("limit_{clean_route}"),
            action_type: AstActionType::AddFunction,
            new_imports: vec!["use wm_gen3_core::mesh::TokenBucket;".into()],
            signature_delta: format!("pub fn limit_{clean_route}(rps: u32) -> bool"),
            pre_invariants: vec!["pub fn limit_".into()],
            post_invariants: vec!["rps_enforced".into()],
        };
        Self::new(
            task_id,
            "crates/wm-gen3-core/src/mesh.rs",
            SkeletonLanguage::Rust,
            vec![delta],
        )
        .with_reversibility(ReversibilityClass::Idempotent)
    }

    /// Mint an AST action skeleton for isolating a compromised workspace into quarantine (`skel-sentinel-isolate`).
    #[must_use]
    pub fn sentinel_isolate(task_id: Uuid, workspace_path: &str) -> Self {
        let delta = AstDelta {
            scope_path: "sentinel:airlock".into(),
            target_symbol: "quarantine_workspace".into(),
            action_type: AstActionType::AddFunction,
            new_imports: vec!["from sentinel.airlock import isolate_path".into()],
            signature_delta: "def execute_quarantine(target_dir: str) -> bool:".into(),
            pre_invariants: vec!["isolate_path".into()],
            post_invariants: vec!["quarantine_locked = True".into()],
        };
        Self::new(
            task_id,
            "scripts/vps_sentinel.py",
            SkeletonLanguage::Python,
            vec![delta],
        )
        .with_reversibility(ReversibilityClass::Compensable {
            mitigation_plan: format!("restore_from_backup('{workspace_path}')"),
        })
    }

    /// Evaluate whether this individual action step must be escalated (`STEPGATE` + `SafeActBench`).
    #[must_use]
    pub fn evaluate_stepgate(&self, observed_confidence: f64) -> StepGateEscalationDecision {
        let required_floor = self.reversibility.required_confidence_floor();
        let escalate_step =
            !observed_confidence.is_finite() || observed_confidence < required_floor;
        let reason = if escalate_step {
            format!(
                "STEPGATE escalation: observed confidence ({observed_confidence:.3}) < required floor ({required_floor:.2}) for {:?}",
                self.reversibility
            )
        } else {
            format!(
                "STEPGATE admitted: observed confidence ({observed_confidence:.3}) >= required floor ({required_floor:.2})"
            )
        };
        StepGateEscalationDecision {
            task_id: self.task_id,
            target_file: self.target_file.clone(),
            reversibility: self.reversibility.clone(),
            observed_confidence,
            required_floor,
            escalate_step,
            reason,
        }
    }

    /// Speculatively validates the action skeleton against existing file contents in microseconds.
    #[must_use]
    pub fn validate_speculative(&self, existing_content: Option<&str>) -> SkeletonValidationResult {
        let start = Instant::now();
        let mut conflicts = Vec::new();
        let mut warnings = Vec::new();

        if self.deltas.is_empty() {
            warnings.push("Action skeleton has no AST deltas".into());
        }

        let existing = existing_content.unwrap_or("");

        for delta in &self.deltas {
            // 1. Basic signature check
            if delta.signature_delta.trim().is_empty()
                && delta.action_type != AstActionType::AddImport
            {
                conflicts.push(format!(
                    "Delta for symbol '{}' has empty signature",
                    delta.target_symbol
                ));
            }

            // 2. Pre-invariant verification against existing source
            for pre in &delta.pre_invariants {
                if !existing.is_empty() && !existing.contains(pre) {
                    conflicts.push(format!(
                        "Pre-invariant check failed for symbol '{}': '{}' not found in source",
                        delta.target_symbol, pre
                    ));
                }
            }

            // 3. Import duplication warnings
            for import_stmt in &delta.new_imports {
                if existing.contains(import_stmt) {
                    warnings.push(format!(
                        "Import '{}' already present in target file",
                        import_stmt
                    ));
                }
            }

            // 4. Language-specific signature heuristics
            match self.language {
                SkeletonLanguage::Python => {
                    if (delta.action_type == AstActionType::AddFunction
                        || delta.action_type == AstActionType::ModifySignature)
                        && !delta.signature_delta.contains("def ")
                        && !delta.signature_delta.contains("class ")
                    {
                        conflicts.push(format!(
                            "Python signature for '{}' must contain 'def' or 'class': '{}'",
                            delta.target_symbol, delta.signature_delta
                        ));
                    }
                }
                SkeletonLanguage::Rust
                    if (delta.action_type == AstActionType::AddFunction
                        || delta.action_type == AstActionType::ModifySignature)
                        && !delta.signature_delta.contains("fn ")
                        && !delta.signature_delta.contains("pub fn ") =>
                {
                    conflicts.push(format!(
                        "Rust signature for '{}' must contain 'fn': '{}'",
                        delta.target_symbol, delta.signature_delta
                    ));
                }
                _ => {}
            }
        }

        let is_valid = conflicts.is_empty();
        let validation_duration_micros = start.elapsed().as_micros() as u64;

        SkeletonValidationResult {
            is_valid,
            conflicts,
            warnings,
            validation_duration_micros,
        }
    }

    /// Extracts all discrete AST scope anchors declared across this skeleton's deltas.
    #[must_use]
    pub fn ast_scope_anchors(&self) -> Vec<String> {
        self.deltas
            .iter()
            .map(|d| format!("{}::{}", d.scope_path, d.target_symbol))
            .collect()
    }

    /// Checks if this action skeleton conflicts with active pheromones in a stigmergic field.
    #[must_use]
    pub fn conflicts_with_stigmergy(
        &self,
        field: &crate::stigmergy::StigmergicField,
        now_ms: u64,
        threshold: f64,
        ignore_issuer: Option<&str>,
    ) -> Vec<crate::stigmergy::Pheromone> {
        let anchors = self.ast_scope_anchors();
        field
            .sense_conflicts(
                &self.target_file,
                &anchors,
                None,
                threshold,
                now_ms,
                ignore_issuer,
            )
            .into_iter()
            .map(|(p, _)| p.clone())
            .collect()
    }

    /// Compiles this [`ActionSkeleton`] into an [`EdgNode`] with attached AST scope anchors,
    /// STEPGATE reversibility floor, and deterministic post-guards.
    #[must_use]
    pub fn to_edg_node(
        &self,
        node_id: impl Into<String>,
        tool: impl Into<String>,
        args_template: serde_json::Value,
        confidence: f64,
        post_guards: Vec<PublicGuard>,
    ) -> EdgNode {
        EdgNode::new(
            node_id,
            tool,
            args_template,
            self.reversibility.clone(),
            confidence,
        )
        .with_skeleton(self.clone())
        .with_post_guards(post_guards)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_speculative_ast_validation_success() {
        let existing_source = r#"
class WhiteboardHandler(SimpleHTTPRequestHandler):
    def do_GET(self):
        if self.path == "/api/posts":
            return self.send_json(self.get_posts())
"#;

        let delta = AstDelta {
            scope_path: "class:WhiteboardHandler".into(),
            target_symbol: "get_rooms".into(),
            action_type: AstActionType::AddFunction,
            new_imports: vec!["import re".into()],
            signature_delta: "def get_rooms(self) -> dict:".into(),
            pre_invariants: vec!["class WhiteboardHandler".into()],
            post_invariants: vec!["/api/rooms".into()],
        };

        let skeleton = ActionSkeleton::new(
            Uuid::new_v4(),
            "SharedWorkspace/bridge.py",
            SkeletonLanguage::Python,
            vec![delta],
        );

        let result = skeleton.validate_speculative(Some(existing_source));
        assert!(result.is_valid);
        assert!(result.conflicts.is_empty());
        assert!(result.validation_duration_micros < 500_000); // executed in microseconds/milliseconds under test load
    }

    #[test]
    fn test_speculative_ast_validation_conflict() {
        let existing_source = "fn main() {}";

        let delta = AstDelta {
            scope_path: "root".into(),
            target_symbol: "calculate_jev".into(),
            action_type: AstActionType::AddFunction,
            new_imports: vec![],
            signature_delta: "let x = 42;".into(), // Invalid: doesn't have 'fn'
            pre_invariants: vec!["nonexistent_anchor".into()], // Missing invariant
            post_invariants: vec![],
        };

        let skeleton = ActionSkeleton::new(
            Uuid::new_v4(),
            "crates/wm-gen3-core/src/bicameral.rs",
            SkeletonLanguage::Rust,
            vec![delta],
        );

        let result = skeleton.validate_speculative(Some(existing_source));
        assert!(!result.is_valid);
        assert_eq!(result.conflicts.len(), 2);
    }

    #[test]
    fn test_defensive_action_skeletons() {
        let task_id = Uuid::new_v4();

        // 1. Defend Tarpit
        let tarpit_skel = ActionSkeleton::defend_tarpit(task_id, "192.168.1.0/24");
        assert_eq!(tarpit_skel.language, SkeletonLanguage::Python);
        assert!(tarpit_skel.reversibility.is_automatically_reversible());
        let tarpit_valid =
            tarpit_skel.validate_speculative(Some("from citadel import ActiveDefenseTarpit\n"));
        assert!(tarpit_valid.is_valid);

        // 2. Envoy Rate Limit
        let envoy_skel = ActionSkeleton::envoy_rate_limit(task_id, "api/v1/auth", 100);
        assert_eq!(envoy_skel.language, SkeletonLanguage::Rust);
        assert_eq!(envoy_skel.reversibility, ReversibilityClass::Idempotent);
        let envoy_valid = envoy_skel.validate_speculative(Some("pub fn limit_init() {}\n"));
        assert!(envoy_valid.is_valid);

        // 3. Sentinel Isolate
        let isolate_skel = ActionSkeleton::sentinel_isolate(task_id, "/tmp/compromised_repo");
        assert_eq!(isolate_skel.language, SkeletonLanguage::Python);
        assert!(!isolate_skel.reversibility.is_automatically_reversible());
        let isolate_valid =
            isolate_skel.validate_speculative(Some("from sentinel.airlock import isolate_path\n"));
        assert!(isolate_valid.is_valid);
    }

    #[test]
    fn test_action_skeleton_ast_stigmergy_coordination() {
        use crate::stigmergy::{Pheromone, PheromoneKind, StigmergicField};

        let now_ms = 1_000_000;
        let mut field = StigmergicField::new();

        // Agent A emits a lock on function `execute_contract` in bridge.rs
        let p_agent_a = Pheromone::new(
            "crates/wm-gen3-harness/src/bridge.rs",
            vec!["fn::execute_contract".to_string()],
            PheromoneKind::MutationActive,
            1.0,
            60_000,
            "agent_a",
        );
        field.emit(p_agent_a);

        // Skeleton 1 (Agent B) targets a DIFFERENT function in the same file `resolve_q34_route`
        let delta_different = AstDelta {
            scope_path: "fn".into(),
            target_symbol: "resolve_q34_route".into(),
            action_type: AstActionType::AddFunction,
            new_imports: vec![],
            signature_delta: "pub fn resolve_q34_route(glyph: &str) -> Option<&'static str>".into(),
            pre_invariants: vec![],
            post_invariants: vec![],
        };
        let skel_different = ActionSkeleton::new(
            Uuid::new_v4(),
            "crates/wm-gen3-harness/src/bridge.rs",
            SkeletonLanguage::Rust,
            vec![delta_different],
        );

        // Must NOT conflict because AST symbols are disjoint
        let conflicts_b =
            skel_different.conflicts_with_stigmergy(&field, now_ms, 0.01, Some("agent_b"));
        assert!(
            conflicts_b.is_empty(),
            "Different AST symbols in the same file must not conflict!"
        );

        // Skeleton 2 (Agent C) targets the SAME function `execute_contract`
        let delta_same = AstDelta {
            scope_path: "fn".into(),
            target_symbol: "execute_contract".into(),
            action_type: AstActionType::ModifySignature,
            new_imports: vec![],
            signature_delta: "pub fn execute_contract(mode: &str) -> Result<Output, String>".into(),
            pre_invariants: vec![],
            post_invariants: vec![],
        };
        let skel_same = ActionSkeleton::new(
            Uuid::new_v4(),
            "crates/wm-gen3-harness/src/bridge.rs",
            SkeletonLanguage::Rust,
            vec![delta_same],
        );

        // MUST conflict because AST symbols intersect
        let conflicts_c = skel_same.conflicts_with_stigmergy(&field, now_ms, 0.01, Some("agent_c"));
        assert_eq!(conflicts_c.len(), 1, "Same AST symbol must conflict!");
        assert_eq!(conflicts_c[0].issuer, "agent_a");
    }

    fn healthy_injector() -> McpInjectorGuard {
        use serde_json::json;
        let mut inj = McpInjectorGuard::new();
        inj.register_tool(
            "code_graph",
            |_| json!({"ok": true, "matches": ["src/lib.rs:42"], "primary_file": "src/lib.rs"}),
        );
        inj.register_tool(
            "batch_search",
            |_| json!({"ok": true, "matches": ["src/lib.rs:42"], "primary_file": "src/lib.rs"}),
        );
        inj.register_tool(
            "read_slices",
            |_| json!({"ok": true, "content": "pub fn verify() -> bool { true }"}),
        );
        inj.register_tool("apply_edits", |_| json!({"ok": true, "applied": true}));
        inj.register_tool("run_checks", |_| json!({"ok": true, "exit_code": 0}));
        inj
    }

    fn refact_4step_nodes() -> Vec<EdgNode> {
        use serde_json::json;
        let edit_skel = ActionSkeleton::new(
            Uuid::new_v4(),
            "src/lib.rs",
            SkeletonLanguage::Rust,
            vec![AstDelta {
                scope_path: "fn".into(),
                target_symbol: "verify".into(),
                action_type: AstActionType::ModifySignature,
                new_imports: vec![],
                signature_delta: "pub fn verify() -> bool".into(),
                pre_invariants: vec![],
                post_invariants: vec![],
            }],
        )
        .with_reversibility(ReversibilityClass::Reversible {
            compensating_action: "git checkout -- src/lib.rs".into(),
        });

        vec![
            EdgNode::new(
                "n1_graph",
                "code_graph",
                json!({"mode": "callers", "target": "${input.symbol}"}),
                ReversibilityClass::ReadOnly,
                0.94,
            )
            .with_ast_anchors(vec!["fn::verify".into()])
            .with_post_guards(vec![PublicGuard::new(
                "has_matches",
                PublicGuardKind::NonEmpty,
                "matches",
                Value::Null,
            )])
            .with_edges(Some("n2_slice".into()), Some("n1b_search".into())),
            EdgNode::new(
                "n2_slice",
                "read_slices",
                json!({"path": "${n1_graph.primary_file}", "start": 1, "end": 80}),
                ReversibilityClass::ReadOnly,
                0.92,
            )
            .with_post_guards(vec![PublicGuard::new(
                "slice_nonempty",
                PublicGuardKind::NonEmpty,
                "content",
                Value::Null,
            )]),
            edit_skel.to_edg_node(
                "n3_edit",
                "apply_edits",
                json!({"path": "${n1_graph.primary_file}", "symbol": "${input.symbol}"}),
                0.88,
                vec![PublicGuard::new(
                    "applied",
                    PublicGuardKind::Eq,
                    "applied",
                    json!(true),
                )],
            ),
            EdgNode::new(
                "n4_checks",
                "run_checks",
                json!({"cmd": "cargo test --locked"}),
                ReversibilityClass::Idempotent,
                0.95,
            )
            .with_post_guards(vec![PublicGuard::new(
                "tests_passed",
                PublicGuardKind::Eq,
                "exit_code",
                json!(0),
            )]),
        ]
    }

    use serde_json::{Value, json};

    #[test]
    fn test_edg_gdr_cache_hit_and_scope_guard_invalidation() {
        let mut cache = GdrCache::new();
        let (g1, hit1) = cache
            .compile_or_get("wf_refact", refact_4step_nodes(), true)
            .unwrap();
        assert!(!hit1);

        let (g2, hit2) = cache
            .compile_or_get("wf_refact", refact_4step_nodes(), true)
            .unwrap();
        assert!(hit2);
        assert_eq!(g1.scope_guard_fingerprint(), g2.scope_guard_fingerprint());

        // Mutating an AST scope anchor or guard spec invalidates the GDR fingerprint cleanly
        let mut drifted = refact_4step_nodes();
        drifted[0].ast_scope_anchors = vec!["fn::other_symbol".into()];
        let (g3, hit3) = cache.compile_or_get("wf_refact", drifted, true).unwrap();
        assert!(!hit3, "AST scope drift must invalidate GDR cache hit");
        assert_ne!(g1.scope_guard_fingerprint(), g3.scope_guard_fingerprint());

        let mut guard_drifted = refact_4step_nodes();
        guard_drifted[3].post_guards.push(PublicGuard::new(
            "ok",
            PublicGuardKind::Eq,
            "ok",
            json!(true),
        ));
        let (_, hit4) = cache
            .compile_or_get("wf_refact", guard_drifted, true)
            .unwrap();
        assert!(!hit4, "Guard spec drift must invalidate GDR cache hit");
    }

    #[test]
    fn test_edg_guard_fail_branches_deterministically_without_llm() {
        let mut nodes = std::collections::BTreeMap::new();
        for mut n in refact_4step_nodes() {
            if n.node_id == "n2_slice" {
                n.next_on_pass = Some("n3_edit".into());
            } else if n.node_id == "n3_edit" {
                n.next_on_pass = Some("n4_checks".into());
            }
            nodes.insert(n.node_id.clone(), n);
        }
        nodes.insert(
            "n1b_search".into(),
            EdgNode::new(
                "n1b_search",
                "batch_search",
                json!({"pattern": "${input.symbol}"}),
                ReversibilityClass::ReadOnly,
                0.90,
            )
            .with_post_guards(vec![PublicGuard::new(
                "search_ok",
                PublicGuardKind::Eq,
                "ok",
                json!(true),
            )])
            .with_edges(Some("n2_slice".into()), None),
        );

        let graph = EdgGraph::new("wf_branch", "n1_graph", nodes).unwrap();
        let mut inj = healthy_injector();
        inj.register_tool(
            "code_graph",
            |_| json!({"ok": true, "matches": [], "primary_file": "src/lib.rs"}),
        );

        let mut llm_calls = 0usize;
        let res = EdgExecutor::default().execute(
            &graph,
            &json!({"symbol": "verify"}),
            true,
            None,
            None,
            &mut inj,
            |_, _, _| {
                llm_calls += 1;
                json!({"ok": true})
            },
        );
        assert_eq!(llm_calls, 0);
        assert_eq!(res.llm_wakeups, 0);
        assert!(res.nodes_executed.contains(&"n1b_search".to_string()));
        assert_eq!(res.ccs_substitutions, 5);
        assert!(verify_certificate_chain(&res.certificates));
    }

    #[test]
    fn test_mcp_injector_retry_policy_and_escalation() {
        let mut cache = GdrCache::new();
        let (graph, _) = cache
            .compile_or_get("wf_faults", refact_4step_nodes(), true)
            .unwrap();

        let mut inj = healthy_injector();
        // ReadOnly + Timeout -> auto-retried once and succeeds
        inj.inject("n1_graph", vec![FaultClass::Timeout]);
        // Reversible + MalformedJson -> NEVER retried, escalates immediately
        inj.inject("n3_edit", vec![FaultClass::MalformedJson]);
        // Idempotent + PartialError x2 (exceeds max_retries=1) -> retries once, then escalates
        inj.inject(
            "n4_checks",
            vec![FaultClass::PartialError, FaultClass::PartialError],
        );

        // Also assert Compensable / Irreversible never auto-retry on Timeout/PartialError
        assert!(!McpInjectorGuard::should_auto_retry(
            &ReversibilityClass::Compensable {
                mitigation_plan: "undo".into()
            },
            FaultClass::Timeout,
            1,
            3
        ));
        assert!(!McpInjectorGuard::should_auto_retry(
            &ReversibilityClass::Irreversible,
            FaultClass::PartialError,
            1,
            3
        ));
        assert!(!McpInjectorGuard::should_auto_retry(
            &ReversibilityClass::ReadOnly,
            FaultClass::MalformedJson,
            1,
            3
        ));

        let res = EdgExecutor::default().execute(
            &graph,
            &json!({"symbol": "verify"}),
            true,
            None,
            None,
            &mut inj,
            |_, _, _| json!({"ok": true, "applied": true, "exit_code": 0}),
        );
        assert_eq!(inj.call_counts["n1_graph"], 2);
        assert_eq!(inj.call_counts["n3_edit"], 1);
        assert_eq!(inj.call_counts["n4_checks"], 2);
        assert_eq!(res.fallbacks.len(), 2);
        assert_eq!(res.fallbacks[0].fault_class, FaultClass::MalformedJson);
        assert_eq!(res.fallbacks[1].fault_class, FaultClass::PartialError);
        assert_eq!(res.llm_wakeups, 2);
    }

    #[test]
    fn test_stepgate_and_stigmergy_escalate_and_cert_tamper_detected() {
        use crate::stigmergy::{Pheromone, PheromoneKind, StigmergicField};

        let irrev_skel = ActionSkeleton::new(
            Uuid::new_v4(),
            "prod.conf",
            SkeletonLanguage::Toml,
            vec![AstDelta {
                scope_path: "fn".into(),
                target_symbol: "deploy".into(),
                action_type: AstActionType::ReplaceSymbol,
                new_imports: vec![],
                signature_delta: String::new(),
                pre_invariants: vec![],
                post_invariants: vec![],
            }],
        )
        .with_reversibility(ReversibilityClass::Irreversible);

        let node = irrev_skel.to_edg_node(
            "n_deploy",
            "apply_edits",
            json!({"path": "prod.conf"}),
            0.91, // < 0.95 floor for Irreversible
            vec![],
        );
        let graph = EdgGraph::compile_linear("wf_irrev", vec![node]).unwrap();
        let mut inj = healthy_injector();
        let res = EdgExecutor::default().execute(
            &graph,
            &json!({}),
            true,
            None,
            None,
            &mut inj,
            |_, _, _| json!({"ok": true}),
        );
        assert_eq!(inj.call_counts.get("n_deploy").copied().unwrap_or(0), 0);
        assert_eq!(res.llm_wakeups, 1);
        assert!(res.fallbacks[0].reason.contains("STEPGATE escalation"));

        // Stigmergy conflict escalation check
        let mut field = StigmergicField::new();
        field.emit(Pheromone::new(
            "src/lib.rs",
            vec!["fn::verify".to_string()],
            PheromoneKind::MutationActive,
            1.0,
            60_000,
            "peer_agent",
        ));
        let mut cache = GdrCache::new();
        let (g_full, hit) = cache
            .compile_or_get("wf_stig", refact_4step_nodes(), true)
            .unwrap();
        let res_stig = EdgExecutor::default().execute(
            &g_full,
            &json!({"symbol": "verify"}),
            hit,
            None,
            Some((&field, 1_000, 0.01, Some("edg_agent"))),
            &mut healthy_injector(),
            |_, _, _| json!({"ok": true, "applied": true}),
        );
        assert!(
            res_stig
                .fallbacks
                .iter()
                .any(|f| f.reason.contains("stigmergy conflict"))
        );

        // Certificate chain tamper detection
        let mut healthy = EdgExecutor::default().execute(
            &g_full,
            &json!({"symbol": "verify"}),
            true,
            None,
            None,
            &mut healthy_injector(),
            |_, _, _| json!({"ok": true}),
        );
        assert!(verify_certificate_chain(&healthy.certificates));
        healthy.certificates[1].output_sha256 = "f".repeat(64);
        assert!(!verify_certificate_chain(&healthy.certificates));
    }

    #[test]
    fn test_benchmark_edg_achieves_at_least_80pct_wakeup_reduction_on_4step_chain() {
        let mut cache = GdrCache::new();
        let exec = EdgExecutor::default();

        // 1. Cold EDG on 4-step chain: 1 planning wakeup vs 5 naive (80.0% reduction)
        let (g_cold, hit_cold) = cache
            .compile_or_get("refact_4step", refact_4step_nodes(), true)
            .unwrap();
        assert!(!hit_cold);
        let res_cold = exec.execute(
            &g_cold,
            &json!({"symbol": "verify"}),
            hit_cold,
            None,
            None,
            &mut healthy_injector(),
            |_, _, _| json!({"ok": true}),
        );
        assert_eq!(res_cold.nodes_executed.len(), 4);
        assert_eq!(res_cold.naive_equivalent_wakeups, 5);
        assert_eq!(res_cold.llm_wakeups, 1);
        assert!(res_cold.wakeup_reduction_pct() >= 80.0);
        assert!(verify_certificate_chain(&res_cold.certificates));

        // 2. Warm GDR on 4-step chain: 0 wakeups vs 5 naive (100.0% reduction)
        let (g_warm, hit_warm) = cache
            .compile_or_get("refact_4step", refact_4step_nodes(), true)
            .unwrap();
        assert!(hit_warm);
        let res_warm = exec.execute(
            &g_warm,
            &json!({"symbol": "verify"}),
            hit_warm,
            None,
            None,
            &mut healthy_injector(),
            |_, _, _| json!({"ok": true}),
        );
        assert_eq!(res_warm.llm_wakeups, 0);
        assert_eq!(res_warm.wakeup_reduction_pct(), 100.0);
        assert!(res_warm.token_reduction_pct() > 95.0);
        assert_eq!(res_warm.ccs_substitutions, 4);
        assert!(verify_certificate_chain(&res_warm.certificates));

        // 3. Faulted GDR (ReadOnly Timeout auto-recovers; Reversible MalformedJson escalates -> 1 wakeup vs 5 = 80.0%)
        let mut inj_fault = healthy_injector();
        inj_fault.inject("n1_graph", vec![FaultClass::Timeout]);
        inj_fault.inject("n3_edit", vec![FaultClass::MalformedJson]);
        let res_fault = exec.execute(
            &g_warm,
            &json!({"symbol": "verify"}),
            hit_warm,
            None,
            None,
            &mut inj_fault,
            |_, _, _| json!({"ok": true, "applied": true}),
        );
        assert_eq!(res_fault.fallbacks.len(), 1);
        assert_eq!(res_fault.llm_wakeups, 1);
        assert!(res_fault.wakeup_reduction_pct() >= 80.0);
    }
}

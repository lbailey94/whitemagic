//! Executable Decision Graph (EDG), Guarded Decision Reuse (GDR),
//! Certified Callback Substitution (CCS), and MCP-Injector fault guard (`#242`).
//!
//! Wires HarnessMM-style deterministic decision graphs directly into WhiteMagic Gen3
//! [`ActionSkeleton`], [`AstDelta`], [`ReversibilityClass`], STEPGATE confidence floors,
//! and AST-scoped [`StigmergicField`] conflict detection.

use crate::action_skeleton::{ActionSkeleton, ReversibilityClass, StepGateEscalationDecision};
use crate::hex_encode;
use crate::stigmergy::StigmergicField;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

/// Simulated or observed MCP tool fault classification (`MCP-Injector`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FaultClass {
    None,
    Timeout,
    MalformedJson,
    PartialError,
    GuardViolation,
}

impl FaultClass {
    /// Only transient transport/upstream faults (`Timeout`, `PartialError`) may be
    /// considered for automatic retry, and only when the node is `ReadOnly` or `Idempotent`.
    #[must_use]
    pub const fn is_retryable(&self) -> bool {
        matches!(self, Self::Timeout | Self::PartialError)
    }

    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Timeout => "timeout",
            Self::MalformedJson => "malformed_json",
            Self::PartialError => "partial_error",
            Self::GuardViolation => "guard_violation",
        }
    }
}

/// Deterministic predicate kind evaluated by [`PublicGuard`] without LLM wakeups.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PublicGuardKind {
    HasKey,
    NonEmpty,
    Eq,
    Gt,
    Regex,
    SchemaKeys,
}

/// Deterministic post-condition guard evaluated against JSON tool outputs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PublicGuard {
    pub name: String,
    pub kind: PublicGuardKind,
    pub field: String,
    #[serde(default)]
    pub expected: Value,
}

impl PublicGuard {
    #[must_use]
    pub fn new(
        name: impl Into<String>,
        kind: PublicGuardKind,
        field: impl Into<String>,
        expected: Value,
    ) -> Self {
        Self {
            name: name.into(),
            kind,
            field: field.into(),
            expected,
        }
    }

    /// Evaluates the guard against a JSON payload without invoking any LLM.
    #[must_use]
    pub fn evaluate(&self, payload: &Value) -> (bool, String) {
        let val = resolve_json_path(payload, &self.field);
        match self.kind {
            PublicGuardKind::HasKey => {
                let ok = val.is_some_and(|v| !v.is_null());
                (ok, format!("has_key({})={ok}", self.field))
            }
            PublicGuardKind::NonEmpty => {
                let ok = val.is_some_and(is_json_truthy);
                (ok, format!("non_empty({})={ok}", self.field))
            }
            PublicGuardKind::Eq => {
                let ok = val.is_some_and(|v| v == &self.expected);
                (
                    ok,
                    format!(
                        "eq({}, {}) got {}",
                        self.field,
                        self.expected,
                        val.map_or_else(|| "null".to_string(), ToString::to_string)
                    ),
                )
            }
            PublicGuardKind::Gt => {
                let threshold = self.expected.as_f64();
                let observed = val.and_then(Value::as_f64);
                let ok = match (observed, threshold) {
                    (Some(v), Some(t)) => v > t,
                    _ => false,
                };
                (ok, format!("gt({}, {})={ok}", self.field, self.expected))
            }
            PublicGuardKind::Regex => {
                let pat = self.expected.as_str().unwrap_or("");
                let ok = match (val.and_then(Value::as_str), Regex::new(pat)) {
                    (Some(s), Ok(rx)) => rx.is_match(s),
                    _ => false,
                };
                (ok, format!("regex({}, {:?})={ok}", self.field, pat))
            }
            PublicGuardKind::SchemaKeys => {
                let req: Vec<String> = self
                    .expected
                    .as_array()
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToString::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let ok = match val.and_then(Value::as_object) {
                    Some(map) => req.iter().all(|k| map.contains_key(k)),
                    None => false,
                };
                (ok, format!("schema_keys({})={ok}", self.field))
            }
        }
    }
}

fn is_json_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(m) => !m.is_empty(),
    }
}

fn resolve_json_path<'a>(obj: &'a Value, dotted: &str) -> Option<&'a Value> {
    if dotted.is_empty() || dotted == "$" {
        return Some(obj);
    }
    let mut cur = obj;
    for part in dotted.split('.') {
        match cur {
            Value::Object(map) => {
                cur = map.get(part)?;
            }
            Value::Array(arr) => {
                let idx: usize = part.parse().ok()?;
                cur = arr.get(idx)?;
            }
            _ => return None,
        }
    }
    Some(cur)
}

fn canonical_sha256(val: &Value) -> String {
    let encoded = serde_json::to_vec(val).unwrap_or_default();
    hex_encode(&Sha256::digest(&encoded))
}

/// Single executable decision node in an [`EdgGraph`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgNode {
    pub node_id: String,
    pub tool: String,
    pub args_template: Value,
    pub reversibility: ReversibilityClass,
    pub confidence: f64,
    pub ast_scope_anchors: Vec<String>,
    pub pre_invariants: Vec<String>,
    pub post_guards: Vec<PublicGuard>,
    pub next_on_pass: Option<String>,
    pub next_on_guard_fail: Option<String>,
    pub timeout_ms: u64,
    pub max_retries: usize,
    #[serde(default)]
    pub skeleton: Option<ActionSkeleton>,
}

impl EdgNode {
    #[must_use]
    pub fn new(
        node_id: impl Into<String>,
        tool: impl Into<String>,
        args_template: Value,
        reversibility: ReversibilityClass,
        confidence: f64,
    ) -> Self {
        Self {
            node_id: node_id.into(),
            tool: tool.into(),
            args_template,
            reversibility,
            confidence,
            ast_scope_anchors: Vec::new(),
            pre_invariants: Vec::new(),
            post_guards: Vec::new(),
            next_on_pass: None,
            next_on_guard_fail: None,
            timeout_ms: 5000,
            max_retries: 1,
            skeleton: None,
        }
    }

    /// Attaches an [`ActionSkeleton`], synchronizing reversibility, AST scope anchors, and pre-invariants.
    #[must_use]
    pub fn with_skeleton(mut self, skeleton: ActionSkeleton) -> Self {
        self.reversibility = skeleton.reversibility.clone();
        self.ast_scope_anchors = skeleton.ast_scope_anchors();
        let mut pre = Vec::new();
        for d in &skeleton.deltas {
            for inv in &d.pre_invariants {
                if !pre.contains(inv) {
                    pre.push(inv.clone());
                }
            }
        }
        self.pre_invariants = pre;
        self.skeleton = Some(skeleton);
        self
    }

    #[must_use]
    pub fn with_ast_anchors(mut self, anchors: Vec<String>) -> Self {
        self.ast_scope_anchors = anchors;
        self
    }

    #[must_use]
    pub fn with_post_guards(mut self, guards: Vec<PublicGuard>) -> Self {
        self.post_guards = guards;
        self
    }

    #[must_use]
    pub fn with_edges(
        mut self,
        next_on_pass: Option<String>,
        next_on_guard_fail: Option<String>,
    ) -> Self {
        self.next_on_pass = next_on_pass;
        self.next_on_guard_fail = next_on_guard_fail;
        self
    }

    #[must_use]
    pub fn with_max_retries(mut self, max_retries: usize) -> Self {
        self.max_retries = max_retries;
        self
    }

    /// Evaluates STEPGATE floor using the attached [`ActionSkeleton`] when present.
    #[must_use]
    pub fn evaluate_stepgate(&self) -> StepGateEscalationDecision {
        if let Some(skel) = &self.skeleton {
            return skel.evaluate_stepgate(self.confidence);
        }
        let required_floor = self.reversibility.required_confidence_floor();
        let escalate_step = !self.confidence.is_finite() || self.confidence < required_floor;
        let reason = if escalate_step {
            format!(
                "STEPGATE escalation: observed confidence ({:.3}) < required floor ({:.2}) for {:?}",
                self.confidence, required_floor, self.reversibility
            )
        } else {
            format!(
                "STEPGATE admitted: observed confidence ({:.3}) >= required floor ({:.2})",
                self.confidence, required_floor
            )
        };
        StepGateEscalationDecision {
            task_id: Uuid::nil(),
            target_file: self.tool.clone(),
            reversibility: self.reversibility.clone(),
            observed_confidence: self.confidence,
            required_floor,
            escalate_step,
            reason,
        }
    }

    /// Deterministic fingerprint covering tool, args, AST-scope anchors, reversibility, and guards.
    #[must_use]
    pub fn scope_guard_fingerprint(&self) -> String {
        let delta_sigs: Vec<Value> = self
            .skeleton
            .as_ref()
            .map(|s| {
                s.deltas
                    .iter()
                    .map(|d| {
                        json!({
                            "scope_path": d.scope_path,
                            "target_symbol": d.target_symbol,
                            "action_type": d.action_type,
                            "signature_delta": d.signature_delta,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let guards: Vec<Value> = self
            .post_guards
            .iter()
            .map(|g| {
                json!({
                    "name": g.name,
                    "kind": g.kind,
                    "field": g.field,
                    "expected": g.expected,
                })
            })
            .collect();
        canonical_sha256(&json!({
            "node_id": self.node_id,
            "tool": self.tool,
            "args_template": self.args_template,
            "reversibility": self.reversibility,
            "ast_scope_anchors": self.ast_scope_anchors,
            "pre_invariants": self.pre_invariants,
            "delta_sigs": delta_sigs,
            "post_guards": guards,
            "next_on_pass": self.next_on_pass,
            "next_on_guard_fail": self.next_on_guard_fail,
        }))
    }
}

/// Compiled Executable Decision Graph representing a reusable multi-step decision plan.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgGraph {
    pub graph_id: String,
    pub workflow_key: String,
    pub entry_node: String,
    pub nodes: BTreeMap<String, EdgNode>,
    pub schema_version: String,
}

impl EdgGraph {
    /// Compiles an ordered sequence of [`EdgNode`]s into a linked [`EdgGraph`].
    ///
    /// Nodes without an explicit `next_on_pass` remain terminal unless wired sequentially
    /// via [`EdgGraph::compile_linear`] or explicit edges.
    pub fn new(
        workflow_key: impl Into<String>,
        entry_node: impl Into<String>,
        nodes: BTreeMap<String, EdgNode>,
    ) -> Result<Self, String> {
        let workflow_key = workflow_key.into();
        let entry_node = entry_node.into();
        if nodes.is_empty() {
            return Err("cannot compile empty workflow into EdgGraph".into());
        }
        if !nodes.contains_key(&entry_node) {
            return Err(format!("entry_node '{entry_node}' not found in nodes"));
        }
        let mut graph = Self {
            graph_id: String::new(),
            workflow_key,
            entry_node,
            nodes,
            schema_version: "harnessmm.edg.v1".into(),
        };
        graph.graph_id = graph.scope_guard_fingerprint()[..16].to_string();
        Ok(graph)
    }

    /// Compiles an ordered list of nodes, automatically linking sequential `next_on_pass`
    /// edges when `next_on_pass` is `None` (except for the final node).
    pub fn compile_linear(
        workflow_key: impl Into<String>,
        mut ordered_nodes: Vec<EdgNode>,
    ) -> Result<Self, String> {
        if ordered_nodes.is_empty() {
            return Err("cannot compile empty workflow into EdgGraph".into());
        }
        let entry_node = ordered_nodes[0].node_id.clone();
        let ids: Vec<String> = ordered_nodes.iter().map(|n| n.node_id.clone()).collect();
        let mut map = BTreeMap::new();
        for (idx, mut node) in ordered_nodes.drain(..).enumerate() {
            if node.next_on_pass.is_none() && idx + 1 < ids.len() {
                node.next_on_pass = Some(ids[idx + 1].clone());
            }
            map.insert(node.node_id.clone(), node);
        }
        Self::new(workflow_key, entry_node, map)
    }

    /// AST-scope + guard-spec fingerprint for GDR cache validation.
    #[must_use]
    pub fn scope_guard_fingerprint(&self) -> String {
        let node_fps: BTreeMap<&String, String> = self
            .nodes
            .iter()
            .map(|(k, v)| (k, v.scope_guard_fingerprint()))
            .collect();
        canonical_sha256(&json!({
            "workflow_key": self.workflow_key,
            "entry_node": self.entry_node,
            "nodes": node_fps,
        }))
    }
}

/// Guarded Decision Reuse (GDR) cache keyed by `workflow_key` and validated by
/// AST-scope + guard-spec fingerprinting.
#[derive(Debug, Default, Clone)]
pub struct GdrCache {
    entries: BTreeMap<String, (String, EdgGraph)>,
}

impl GdrCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Compiles or reuses a cached [`EdgGraph`]. Returns `(graph, gdr_cache_hit)`.
    ///
    /// A cache hit occurs ONLY when `allow_gdr_cache` is true, `workflow_key` is cached,
    /// and the compiled AST-scope + guard-spec fingerprint matches exactly.
    pub fn compile_or_get(
        &mut self,
        workflow_key: &str,
        nodes: Vec<EdgNode>,
        allow_gdr_cache: bool,
    ) -> Result<(EdgGraph, bool), String> {
        let candidate = EdgGraph::compile_linear(workflow_key, nodes)?;
        self.register_or_get(candidate, allow_gdr_cache)
    }

    /// Registers or reuses a pre-built [`EdgGraph`] (preserving explicit branching edges).
    pub fn register_or_get(
        &mut self,
        candidate: EdgGraph,
        allow_gdr_cache: bool,
    ) -> Result<(EdgGraph, bool), String> {
        let fp = candidate.scope_guard_fingerprint();
        if allow_gdr_cache {
            if let Some((cached_fp, cached_graph)) = self.entries.get(&candidate.workflow_key) {
                if cached_fp == &fp {
                    return Ok((cached_graph.clone(), true));
                }
            }
        }
        self.entries
            .insert(candidate.workflow_key.clone(), (fp, candidate.clone()));
        Ok((candidate, false))
    }

    #[must_use]
    pub fn cached_keys(&self) -> Vec<String> {
        self.entries.keys().cloned().collect()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Cryptographic receipt emitted by Certified Callback Substitution (CCS).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SubstitutionCertificate {
    pub graph_id: String,
    pub node_id: String,
    pub tool: String,
    pub input_sha256: String,
    pub output_sha256: String,
    pub guard_verdicts: Vec<String>,
    pub stepgate_floor: f64,
    pub observed_confidence: f64,
    pub prev_cert_sha256: String,
    pub cert_sha256: String,
}

impl SubstitutionCertificate {
    #[must_use]
    pub fn compute_hash(
        graph_id: &str,
        node_id: &str,
        tool: &str,
        input_sha256: &str,
        output_sha256: &str,
        guard_verdicts: &[String],
        stepgate_floor: f64,
        observed_confidence: f64,
        prev_cert_sha256: &str,
    ) -> String {
        canonical_sha256(&json!({
            "graph_id": graph_id,
            "node_id": node_id,
            "tool": tool,
            "input_sha256": input_sha256,
            "output_sha256": output_sha256,
            "guard_verdicts": guard_verdicts,
            "stepgate_floor": stepgate_floor,
            "observed_confidence": observed_confidence,
            "prev_cert_sha256": prev_cert_sha256,
        }))
    }
}

/// Verifies the SHA-256 hash chain across a sequence of [`SubstitutionCertificate`]s.
#[must_use]
pub fn verify_certificate_chain(certs: &[SubstitutionCertificate]) -> bool {
    let mut prev = "0".repeat(64);
    for c in certs {
        if c.prev_cert_sha256 != prev {
            return false;
        }
        let expected = SubstitutionCertificate::compute_hash(
            &c.graph_id,
            &c.node_id,
            &c.tool,
            &c.input_sha256,
            &c.output_sha256,
            &c.guard_verdicts,
            c.stepgate_floor,
            c.observed_confidence,
            &c.prev_cert_sha256,
        );
        if c.cert_sha256 != expected {
            return false;
        }
        prev = c.cert_sha256.clone();
    }
    true
}

/// Recorded whenever CCS/EDG yields safely back to the LLM actor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FallbackEvent {
    pub node_id: String,
    pub tool: String,
    pub reason: String,
    pub fault_class: FaultClass,
    pub attempts: usize,
    pub escalated_to_llm: bool,
}

/// Summary metrics and receipts for an [`EdgExecutor`] run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct EdgExecutionResult {
    pub ok: bool,
    pub graph_id: String,
    pub gdr_cache_hit: bool,
    pub nodes_executed: Vec<String>,
    pub ccs_substitutions: usize,
    pub llm_wakeups: usize,
    pub naive_equivalent_wakeups: usize,
    pub tokens_used: usize,
    pub naive_equivalent_tokens: usize,
    pub certificates: Vec<SubstitutionCertificate>,
    pub fallbacks: Vec<FallbackEvent>,
    pub outputs: BTreeMap<String, Value>,
}

impl EdgExecutionResult {
    #[must_use]
    pub fn wakeup_reduction_pct(&self) -> f64 {
        if self.naive_equivalent_wakeups == 0 {
            return 0.0;
        }
        let ratio = 1.0 - (self.llm_wakeups as f64 / self.naive_equivalent_wakeups as f64);
        (ratio * 10_000.0).round() / 100.0
    }

    #[must_use]
    pub fn token_reduction_pct(&self) -> f64 {
        if self.naive_equivalent_tokens == 0 {
            return 0.0;
        }
        let ratio = 1.0 - (self.tokens_used as f64 / self.naive_equivalent_tokens as f64);
        (ratio * 10_000.0).round() / 100.0
    }
}

type ToolHandler = Box<dyn FnMut(&Value) -> Value>;

/// Fault-injecting MCP tool guard (`MCP-Injector`).
///
/// Enforces the strict reversibility-aware retry contract:
/// auto-retries ONLY `ReadOnly` / `Idempotent` nodes on `Timeout` / `PartialError`,
/// and immediately escalates `Reversible` / `Compensable` / `Irreversible` or `MalformedJson`.
#[derive(Default)]
pub struct McpInjectorGuard {
    tools: BTreeMap<String, ToolHandler>,
    fault_schedule: BTreeMap<String, Vec<FaultClass>>,
    pub call_counts: BTreeMap<String, usize>,
}

impl McpInjectorGuard {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_tool<F>(&mut self, tool: impl Into<String>, handler: F)
    where
        F: FnMut(&Value) -> Value + 'static,
    {
        self.tools.insert(tool.into(), Box::new(handler));
    }

    pub fn inject(&mut self, target: impl Into<String>, faults: Vec<FaultClass>) {
        self.fault_schedule.insert(target.into(), faults);
    }

    /// Returns `true` iff automatic CCS retry is permitted for `(reversibility, fault, attempt)`.
    #[must_use]
    pub const fn should_auto_retry(
        reversibility: &ReversibilityClass,
        fault: FaultClass,
        attempt: usize,
        max_retries: usize,
    ) -> bool {
        reversibility.is_automatically_retryable()
            && fault.is_retryable()
            && attempt <= max_retries
    }

    /// Invokes the underlying tool (or fault schedule), returning raw JSON wire output.
    pub fn call(
        &mut self,
        node_id: &str,
        tool: &str,
        args: &Value,
        timeout_ms: u64,
    ) -> Result<String, (FaultClass, String)> {
        let idx = *self.call_counts.get(node_id).unwrap_or(&0);
        self.call_counts.insert(node_id.to_string(), idx + 1);

        let fault = self
            .fault_schedule
            .get(node_id)
            .or_else(|| self.fault_schedule.get(tool))
            .and_then(|sched| sched.get(idx).copied())
            .unwrap_or(FaultClass::None);

        match fault {
            FaultClass::Timeout => Err((
                FaultClass::Timeout,
                format!("MCP request timed out after {timeout_ms}ms"),
            )),
            FaultClass::MalformedJson => Ok("{\"ok\": true, \"truncated\": ".to_string()),
            FaultClass::PartialError => Ok(json!({
                "isError": true,
                "error": "partial upstream failure: index stale",
                "partial": true,
            })
            .to_string()),
            FaultClass::GuardViolation => Ok(json!({
                "ok": true,
                "matches": [],
                "status": "empty_unexpected",
            })
            .to_string()),
            FaultClass::None => {
                let handler = self.tools.get_mut(tool).ok_or_else(|| {
                    (
                        FaultClass::PartialError,
                        format!("unknown MCP tool '{tool}'"),
                    )
                })?;
                let out = handler(args);
                serde_json::to_string(&out).map_err(|e| {
                    (
                        FaultClass::MalformedJson,
                        format!("serialization error: {e}"),
                    )
                })
            }
        }
    }
}

/// Deterministic EDG + CCS executor with STEPGATE, stigmergy conflict checks,
/// and automatic LLM fallback.
#[derive(Debug, Clone)]
pub struct EdgExecutor {
    pub tokens_per_llm_turn: usize,
    pub tokens_per_ccs_step: usize,
    pub gdr_compile_tokens: usize,
}

impl Default for EdgExecutor {
    fn default() -> Self {
        Self {
            tokens_per_llm_turn: 1850,
            tokens_per_ccs_step: 65,
            gdr_compile_tokens: 420,
        }
    }
}

impl EdgExecutor {
    #[must_use]
    pub fn execute<F>(
        &self,
        graph: &EdgGraph,
        initial_context: &Value,
        gdr_cache_hit: bool,
        workspace_text: Option<&str>,
        stigmergy: Option<(&StigmergicField, u64, f64, Option<&str>)>,
        injector: &mut McpInjectorGuard,
        mut llm_actor: F,
    ) -> EdgExecutionResult
    where
        F: FnMut(&EdgNode, &Value, &str) -> Value,
    {
        let mut outputs: BTreeMap<String, Value> = BTreeMap::new();
        let mut nodes_executed: Vec<String> = Vec::new();
        let mut certs: Vec<SubstitutionCertificate> = Vec::new();
        let mut fallbacks: Vec<FallbackEvent> = Vec::new();

        let mut llm_wakeups = usize::from(!gdr_cache_hit);
        let mut tokens_used = if gdr_cache_hit {
            0
        } else {
            self.gdr_compile_tokens
        };
        let mut ccs_substitutions = 0usize;
        let mut prev_cert = "0".repeat(64);

        let mut cur_id = Some(graph.entry_node.clone());
        let max_steps = graph.nodes.len() * 3 + 4;
        let mut visited = 0usize;

        while let Some(nid) = cur_id.take() {
            if visited >= max_steps {
                break;
            }
            visited += 1;
            let Some(node) = graph.nodes.get(&nid) else {
                break;
            };
            nodes_executed.push(nid.clone());
            let bound_args = bind_args_template(&node.args_template, initial_context, &outputs);

            // 1. AST-scoped Stigmergy conflict check (via ActionSkeleton::conflicts_with_stigmergy)
            if let (Some((field, now_ms, threshold, issuer)), Some(skel)) = (stigmergy, &node.skeleton)
            {
                let conflicts = skel.conflicts_with_stigmergy(field, now_ms, threshold, issuer);
                if !conflicts.is_empty() {
                    let reason = format!(
                        "stigmergy conflict on {} ({} active pheromone(s))",
                        skel.target_file,
                        conflicts.len()
                    );
                    llm_wakeups += 1;
                    tokens_used += self.tokens_per_llm_turn;
                    let fb = llm_actor(node, &bound_args, &reason);
                    outputs.insert(nid.clone(), fb);
                    fallbacks.push(FallbackEvent {
                        node_id: nid,
                        tool: node.tool.clone(),
                        reason,
                        fault_class: FaultClass::None,
                        attempts: 0,
                        escalated_to_llm: true,
                    });
                    cur_id.clone_from(&node.next_on_pass);
                    continue;
                }
            }

            // 2. Pre-invariants & ActionSkeleton speculative validation
            let pre_ok = match workspace_text {
                Some(ws) if !ws.is_empty() => {
                    let inv_ok = node.pre_invariants.iter().all(|inv| ws.contains(inv));
                    let skel_ok = node
                        .skeleton
                        .as_ref()
                        .is_none_or(|s| s.validate_speculative(Some(ws)).is_valid);
                    inv_ok && skel_ok
                }
                _ => true,
            };

            let stepgate = node.evaluate_stepgate();
            if !pre_ok || stepgate.escalate_step {
                let reason = if stepgate.escalate_step {
                    stepgate.reason
                } else {
                    "pre_invariant or speculative AST validation failed".to_string()
                };
                llm_wakeups += 1;
                tokens_used += self.tokens_per_llm_turn;
                let fb = llm_actor(node, &bound_args, &reason);
                outputs.insert(nid.clone(), fb);
                fallbacks.push(FallbackEvent {
                    node_id: nid,
                    tool: node.tool.clone(),
                    reason,
                    fault_class: FaultClass::None,
                    attempts: 0,
                    escalated_to_llm: true,
                });
                cur_id.clone_from(&node.next_on_pass);
                continue;
            }

            // 3. Certified Callback Substitution (CCS) via McpInjectorGuard
            let mut attempt = 0usize;
            let mut last_fault = FaultClass::None;
            let mut last_err = String::new();
            let mut parsed: Option<Value> = None;

            loop {
                attempt += 1;
                let call_res = injector.call(&nid, &node.tool, &bound_args, node.timeout_ms);
                let fault_info = match call_res {
                    Err((fault, msg)) => Some((fault, msg)),
                    Ok(raw) => match serde_json::from_str::<Value>(&raw) {
                        Err(e) => Some((
                            FaultClass::MalformedJson,
                            format!("malformed JSON from MCP tool: {e}"),
                        )),
                        Ok(val) => {
                            let is_err = val
                                .get("isError")
                                .and_then(Value::as_bool)
                                .unwrap_or(false);
                            if !val.is_object() || is_err {
                                let msg = val
                                    .get("error")
                                    .and_then(Value::as_str)
                                    .unwrap_or("MCP tool returned isError=true")
                                    .to_string();
                                Some((FaultClass::PartialError, msg))
                            } else {
                                parsed = Some(val);
                                None
                            }
                        }
                    },
                };

                if let Some((fault, msg)) = fault_info {
                    last_fault = fault;
                    last_err = msg;
                    if McpInjectorGuard::should_auto_retry(
                        &node.reversibility,
                        fault,
                        attempt,
                        node.max_retries,
                    ) {
                        continue;
                    }
                    break;
                }
                break;
            }

            let Some(tool_out) = parsed else {
                llm_wakeups += 1;
                tokens_used += self.tokens_per_llm_turn;
                let reason = format!("{}: {last_err}", last_fault.as_str());
                let fb = llm_actor(node, &bound_args, &reason);
                outputs.insert(nid.clone(), fb);
                fallbacks.push(FallbackEvent {
                    node_id: nid,
                    tool: node.tool.clone(),
                    reason: last_err,
                    fault_class: last_fault,
                    attempts: attempt,
                    escalated_to_llm: true,
                });
                cur_id.clone_from(&node.next_on_pass);
                continue;
            };

            // 4. Deterministic PublicGuard evaluation
            let mut verdicts = Vec::with_capacity(node.post_guards.len());
            let mut guards_ok = true;
            for g in &node.post_guards {
                let (ok, detail) = g.evaluate(&tool_out);
                verdicts.push(detail);
                if !ok {
                    guards_ok = false;
                }
            }
            outputs.insert(nid.clone(), tool_out.clone());

            if !guards_ok {
                if let Some(fail_next) = &node.next_on_guard_fail {
                    ccs_substitutions += 1;
                    tokens_used += self.tokens_per_ccs_step;
                    let cert = mint_cert(
                        &graph.graph_id,
                        &nid,
                        &node.tool,
                        &bound_args,
                        &tool_out,
                        verdicts,
                        stepgate.required_floor,
                        node.confidence,
                        &prev_cert,
                    );
                    prev_cert.clone_from(&cert.cert_sha256);
                    certs.push(cert);
                    cur_id = Some(fail_next.clone());
                    continue;
                }

                let joined = verdicts.join("; ");
                let reason = format!("guard_violation: {joined}");
                llm_wakeups += 1;
                tokens_used += self.tokens_per_llm_turn;
                let fb = llm_actor(node, &bound_args, &reason);
                outputs.insert(nid.clone(), fb);
                fallbacks.push(FallbackEvent {
                    node_id: nid,
                    tool: node.tool.clone(),
                    reason: joined,
                    fault_class: FaultClass::GuardViolation,
                    attempts: attempt,
                    escalated_to_llm: true,
                });
                cur_id.clone_from(&node.next_on_pass);
                continue;
            }

            // 5. Clean CCS substitution: mint SHA-256 certificate
            ccs_substitutions += 1;
            tokens_used += self.tokens_per_ccs_step;
            let cert = mint_cert(
                &graph.graph_id,
                &nid,
                &node.tool,
                &bound_args,
                &tool_out,
                verdicts,
                stepgate.required_floor,
                node.confidence,
                &prev_cert,
            );
            prev_cert.clone_from(&cert.cert_sha256);
            certs.push(cert);
            cur_id.clone_from(&node.next_on_pass);
        }

        let naive_equivalent_wakeups = nodes_executed.len() + 1;
        let naive_equivalent_tokens = naive_equivalent_wakeups * self.tokens_per_llm_turn;

        EdgExecutionResult {
            ok: true,
            graph_id: graph.graph_id.clone(),
            gdr_cache_hit,
            nodes_executed,
            ccs_substitutions,
            llm_wakeups,
            naive_equivalent_wakeups,
            tokens_used,
            naive_equivalent_tokens,
            certificates: certs,
            fallbacks,
            outputs,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mint_cert(
    graph_id: &str,
    node_id: &str,
    tool: &str,
    bound_args: &Value,
    tool_out: &Value,
    guard_verdicts: Vec<String>,
    stepgate_floor: f64,
    observed_confidence: f64,
    prev_cert_sha256: &str,
) -> SubstitutionCertificate {
    let input_sha256 = canonical_sha256(bound_args);
    let output_sha256 = canonical_sha256(tool_out);
    let cert_sha256 = SubstitutionCertificate::compute_hash(
        graph_id,
        node_id,
        tool,
        &input_sha256,
        &output_sha256,
        &guard_verdicts,
        stepgate_floor,
        observed_confidence,
        prev_cert_sha256,
    );
    SubstitutionCertificate {
        graph_id: graph_id.to_string(),
        node_id: node_id.to_string(),
        tool: tool.to_string(),
        input_sha256,
        output_sha256,
        guard_verdicts,
        stepgate_floor,
        observed_confidence,
        prev_cert_sha256: prev_cert_sha256.to_string(),
        cert_sha256,
    }
}

fn bind_args_template(
    template: &Value,
    initial_context: &Value,
    outputs: &BTreeMap<String, Value>,
) -> Value {
    match template {
        Value::String(s) => {
            if let Some(expr) = s.strip_prefix("${").and_then(|r| r.strip_suffix('}')) {
                if !expr.contains("${") {
                    return lookup_binding(expr, initial_context, outputs).unwrap_or(Value::Null);
                }
            }
            let mut out = s.clone();
            while let Some(start) = out.find("${") {
                let Some(rel_end) = out[start + 2..].find('}') else {
                    break;
                };
                let expr = out[start + 2..start + 2 + rel_end].to_string();
                let rep = lookup_binding(&expr, initial_context, outputs)
                    .map(|v| match v {
                        Value::String(inner) => inner,
                        Value::Null => String::new(),
                        other => other.to_string(),
                    })
                    .unwrap_or_default();
                out.replace_range(start..start + 2 + rel_end + 1, &rep);
            }
            Value::String(out)
        }
        Value::Array(arr) => Value::Array(
            arr.iter()
                .map(|item| bind_args_template(item, initial_context, outputs))
                .collect(),
        ),
        Value::Object(map) => {
            let mut next = serde_json::Map::new();
            for (k, v) in map {
                next.insert(k.clone(), bind_args_template(v, initial_context, outputs));
            }
            Value::Object(next)
        }
        other => other.clone(),
    }
}

fn lookup_binding(
    expr: &str,
    initial_context: &Value,
    outputs: &BTreeMap<String, Value>,
) -> Option<Value> {
    if let Some(sub) = expr.strip_prefix("input.") {
        return resolve_json_path(initial_context, sub).cloned();
    }
    if expr == "input" {
        return Some(initial_context.clone());
    }
    if let Some((node_id, rest)) = expr.split_once('.') {
        if let Some(node_out) = outputs.get(node_id) {
            return resolve_json_path(node_out, rest).cloned();
        }
    } else if let Some(node_out) = outputs.get(expr) {
        return Some(node_out.clone());
    }
    None
}

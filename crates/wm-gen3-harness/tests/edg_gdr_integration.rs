//! Integration tests for Executable Decision Graph (EDG), Guarded Decision Reuse (GDR),
//! and MCP-Injector fault handling wired through `wm-gen3-core::edg`.

#![forbid(unsafe_code)]

use serde_json::{Value, json};
use uuid::Uuid;
use wm_gen3_core::action_skeleton::{
    ActionSkeleton, AstActionType, AstDelta, ReversibilityClass, SkeletonLanguage,
};
use wm_gen3_core::edg::{
    EdgExecutor, EdgNode, FaultClass, GdrCache, McpInjectorGuard, PublicGuard, PublicGuardKind,
    verify_certificate_chain,
};

fn build_harness_workflow_nodes() -> Vec<EdgNode> {
    let edit_skeleton = ActionSkeleton::new(
        Uuid::new_v4(),
        "crates/wm-gen3-core/src/lib.rs",
        SkeletonLanguage::Rust,
        vec![AstDelta {
            scope_path: "fn".into(),
            target_symbol: "verify_edg_wire".into(),
            action_type: AstActionType::ModifySignature,
            new_imports: vec![],
            signature_delta: "pub fn verify_edg_wire() -> bool".into(),
            pre_invariants: vec![],
            post_invariants: vec![],
        }],
    )
    .with_reversibility(ReversibilityClass::Reversible {
        compensating_action: "git checkout -- crates/wm-gen3-core/src/lib.rs".into(),
    });

    vec![
        EdgNode::new(
            "n1_lookup",
            "code_graph",
            json!({"mode": "defs", "target": "${input.symbol}"}),
            ReversibilityClass::ReadOnly,
            0.96,
        )
        .with_ast_anchors(vec!["fn::verify_edg_wire".into()])
        .with_max_retries(2)
        .with_post_guards(vec![
            PublicGuard::new(
                "has_primary",
                PublicGuardKind::HasKey,
                "primary_file",
                Value::Null,
            ),
            PublicGuard::new(
                "matches_nonempty",
                PublicGuardKind::NonEmpty,
                "matches",
                Value::Null,
            ),
        ]),
        edit_skeleton.to_edg_node(
            "n2_apply",
            "apply_edits",
            json!({"path": "${n1_lookup.primary_file}", "symbol": "${input.symbol}"}),
            0.90,
            vec![PublicGuard::new(
                "applied_true",
                PublicGuardKind::Eq,
                "applied",
                json!(true),
            )],
        ),
        EdgNode::new(
            "n3_verify",
            "run_checks",
            json!({"cmd": "cargo test -p wm-gen3-core --lib"}),
            ReversibilityClass::Idempotent,
            0.97,
        )
        .with_post_guards(vec![PublicGuard::new(
            "exit_zero",
            PublicGuardKind::Eq,
            "exit_code",
            json!(0),
        )]),
    ]
}

fn healthy_harness_injector() -> McpInjectorGuard {
    let mut inj = McpInjectorGuard::new();
    inj.register_tool("code_graph", |_| {
        json!({
            "ok": true,
            "primary_file": "crates/wm-gen3-core/src/lib.rs",
            "matches": ["crates/wm-gen3-core/src/lib.rs:46"]
        })
    });
    inj.register_tool("apply_edits", |_| json!({"ok": true, "applied": true}));
    inj.register_tool("run_checks", |_| json!({"ok": true, "exit_code": 0}));
    inj
}

#[test]
fn edg_gdr_cache_hit_runs_with_zero_llm_wakeups_and_valid_cert_chain() {
    let mut cache = GdrCache::new();
    let exec = EdgExecutor::default();

    // 1. Cold compile & execute: 1 planning wakeup, GDR cache miss.
    let (cold_graph, cold_hit) = cache
        .compile_or_get("harness_edg_3step", build_harness_workflow_nodes(), true)
        .expect("compile cold EDG graph");
    assert!(!cold_hit, "first compilation must be a GDR cache miss");

    let mut cold_llm_calls = 0usize;
    let cold_res = exec.execute(
        &cold_graph,
        &json!({"symbol": "verify_edg_wire"}),
        cold_hit,
        None,
        None,
        &mut healthy_harness_injector(),
        |_, _, _| {
            cold_llm_calls += 1;
            json!({"ok": true})
        },
    );
    assert!(cold_res.ok);
    assert!(!cold_res.gdr_cache_hit);
    assert_eq!(cold_res.llm_wakeups, 1);
    assert_eq!(cold_llm_calls, 0);
    assert_eq!(cold_res.ccs_substitutions, 3);
    assert!(verify_certificate_chain(&cold_res.certificates));

    // 2. Warm reuse from GdrCache: gdr_cache_hit == true, llm_wakeups == 0.
    let (warm_graph, warm_hit) = cache
        .compile_or_get("harness_edg_3step", build_harness_workflow_nodes(), true)
        .expect("reuse warm EDG graph");
    assert!(warm_hit, "identical AST scope and guards must hit GdrCache");
    assert_eq!(
        cold_graph.scope_guard_fingerprint(),
        warm_graph.scope_guard_fingerprint()
    );

    let mut warm_llm_calls = 0usize;
    let warm_res = exec.execute(
        &warm_graph,
        &json!({"symbol": "verify_edg_wire"}),
        warm_hit,
        None,
        None,
        &mut healthy_harness_injector(),
        |_, _, _| {
            warm_llm_calls += 1;
            json!({"ok": true})
        },
    );
    assert!(warm_res.ok);
    assert!(warm_res.gdr_cache_hit);
    assert_eq!(warm_res.llm_wakeups, 0);
    assert_eq!(warm_llm_calls, 0);
    assert_eq!(warm_res.ccs_substitutions, 3);
    assert_eq!(warm_res.wakeup_reduction_pct(), 100.0);
    assert!(verify_certificate_chain(&warm_res.certificates));
}

#[test]
fn edg_mcp_injector_malformed_json_escalates_without_retry() {
    assert!(!McpInjectorGuard::should_auto_retry(
        &ReversibilityClass::ReadOnly,
        FaultClass::MalformedJson,
        1,
        3,
    ));
    assert!(!McpInjectorGuard::should_auto_retry(
        &ReversibilityClass::Reversible {
            compensating_action: "revert".into()
        },
        FaultClass::MalformedJson,
        1,
        3,
    ));

    let mut cache = GdrCache::new();
    let (_, _) = cache
        .compile_or_get("harness_edg_faults", build_harness_workflow_nodes(), true)
        .expect("warm GDR cache");
    let (warm_graph, warm_hit) = cache
        .compile_or_get("harness_edg_faults", build_harness_workflow_nodes(), true)
        .expect("get cached EDG graph");
    assert!(warm_hit);

    let mut inj = healthy_harness_injector();
    // Transient Timeout on ReadOnly node auto-retries once and recovers without LLM wakeup.
    inj.inject("n1_lookup", vec![FaultClass::Timeout]);
    // MalformedJson on Reversible node MUST NOT retry and MUST escalate to the LLM actor.
    inj.inject("n2_apply", vec![FaultClass::MalformedJson]);

    let mut escalation_reasons = Vec::new();
    let res = EdgExecutor::default().execute(
        &warm_graph,
        &json!({"symbol": "verify_edg_wire"}),
        warm_hit,
        None,
        None,
        &mut inj,
        |node, _args, reason| {
            escalation_reasons.push((node.node_id.clone(), reason.to_string()));
            json!({"ok": true, "applied": true})
        },
    );

    assert!(res.ok);
    assert!(res.gdr_cache_hit);
    assert_eq!(inj.call_counts["n1_lookup"], 2);
    assert_eq!(
        inj.call_counts["n2_apply"], 1,
        "MalformedJson must never auto-retry"
    );
    assert_eq!(res.fallbacks.len(), 1);
    assert_eq!(res.fallbacks[0].node_id, "n2_apply");
    assert_eq!(res.fallbacks[0].fault_class, FaultClass::MalformedJson);
    assert_eq!(res.fallbacks[0].attempts, 1);
    assert!(res.fallbacks[0].escalated_to_llm);
    assert_eq!(res.llm_wakeups, 1);
    assert_eq!(escalation_reasons.len(), 1);
    assert_eq!(escalation_reasons[0].0, "n2_apply");
    assert!(escalation_reasons[0].1.contains("malformed_json"));
}

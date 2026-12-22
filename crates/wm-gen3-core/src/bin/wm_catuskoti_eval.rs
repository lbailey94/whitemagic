//! Fast CLI bridge exposing `wm_gen3_core::catuskoti::EpistemicQuadruple::evaluate_status()`.
//!
//! Accepts JSON or JSONL of epistemic quadruples, SIM rule pairs, or raw `sim_ledger.jsonl` rows
//! and emits exact K1/K2/K3/K4/K0a/K0b counts and per-item `EpistemicStatus` verdicts.

#![forbid(unsafe_code)]

use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::io::{self, Read};
use std::process::ExitCode;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use wm_gen3_core::catuskoti::{
    CatuskotiPolicy, Context, EpistemicQuadruple, EpistemicStatus, FrameFailure,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputMode {
    Auto,
    Sim,
    Quads,
}

#[derive(Debug, Default, Serialize)]
struct StatusCounts {
    #[serde(rename = "K1")]
    k1: usize,
    #[serde(rename = "K2")]
    k2: usize,
    #[serde(rename = "K3")]
    k3: usize,
    #[serde(rename = "K4")]
    k4: usize,
    #[serde(rename = "K0a")]
    k0a: usize,
    #[serde(rename = "K0b")]
    k0b: usize,
    #[serde(rename = "UNRESOLVED")]
    unresolved: usize,
}

#[derive(Debug, Serialize)]
struct ItemEvaluation {
    id: String,
    domain: String,
    status_code: String,
    kind: String,
    corner: Option<String>,
    positive_evidence: f32,
    negative_evidence: f32,
    frame_coherence: f32,
    confidence: Option<f32>,
    margin_gap: Option<f32>,
    reason: Option<String>,
}

#[derive(Debug, Serialize)]
struct EvalReport {
    schema: &'static str,
    mode: &'static str,
    total: usize,
    counts: StatusCounts,
    gate_pass: bool,
    blocked: bool,
    contradictions: usize,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    statuses: Vec<ItemEvaluation>,
}

#[derive(Debug, Deserialize)]
struct K0bSpec {
    dichotomy: (String, String),
    #[serde(default)]
    interaction: Vec<String>,
    #[serde(default)]
    witness: String,
}

#[derive(Debug, Default)]
struct SimTargetAccum {
    sample_target: String,
    domain: String,
    kept_count: usize,
    failed_count: usize,
    explicit_k3: bool,
    explicit_k4: bool,
}

fn parse_usage_exit(msg: &str) -> ! {
    eprintln!("error: {msg}");
    eprintln!(
        "usage: wm-catuskoti-eval [--input PATH|-] [--mode auto|sim|quads] [--cutoff-epoch SEC] [--no-tool-failures] [--summary-only] [--gate] [--json]"
    );
    std::process::exit(64);
}

fn parse_timestamp_epoch(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(num) = trimmed.parse::<f64>() {
                return Some(num);
            }
            // Support trailing 'Z' and "+00:00" RFC3339 timestamps
            OffsetDateTime::parse(trimmed, &Rfc3339)
                .ok()
                .map(|dt| (dt.unix_timestamp_nanos() as f64) / 1e9)
        }
        _ => None,
    }
}

fn is_quad_object(obj: &serde_json::Map<String, Value>) -> bool {
    obj.contains_key("positive")
        || obj.contains_key("positive_evidence")
        || obj.contains_key("negative")
        || obj.contains_key("negative_evidence")
        || obj.contains_key("frame_coherence")
        || obj.contains_key("required_predicates")
        || obj.contains_key("predicates")
        || obj.contains_key("causal_interaction_failure")
        || obj.contains_key("k0b")
}

fn parse_input_records(raw: &str) -> Result<Vec<Value>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }

    if trimmed.starts_with('[') {
        let arr: Vec<Value> =
            serde_json::from_str(trimmed).map_err(|e| format!("invalid JSON array: {e}"))?;
        return Ok(arr);
    }

    if let Ok(single) = serde_json::from_str::<Value>(trimmed) {
        if let Value::Object(ref map) = single {
            for key in ["items", "quadruples", "sim_rows", "rows", "records"] {
                if let Some(Value::Array(arr)) = map.get(key) {
                    return Ok(arr.clone());
                }
            }
        }
        return Ok(vec![single]);
    }

    let mut out = Vec::new();
    for (idx, line) in raw.lines().enumerate() {
        let ln = line.trim();
        if ln.is_empty() {
            continue;
        }
        let val: Value = serde_json::from_str(ln)
            .map_err(|e| format!("invalid JSONL on line {}: {e}", idx + 1))?;
        out.push(val);
    }
    Ok(out)
}

fn build_context_from_obj(obj: &serde_json::Map<String, Value>, default_domain: &str) -> Context {
    if let Some(ctx_val) = obj.get("context") {
        if let Ok(ctx) = serde_json::from_value::<Context>(ctx_val.clone()) {
            return ctx;
        }
    }
    let domain = obj
        .get("domain")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(default_domain);
    let mut ctx = Context::new(domain);
    if let Some(Value::Array(arr)) = obj.get("ontology") {
        for item in arr {
            if let Some(s) = item.as_str() {
                ctx = ctx.with_ontology_predicate(s);
            }
        }
    }
    if let Some(Value::Array(arr)) = obj.get("assumptions") {
        for item in arr {
            if let Some(s) = item.as_str() {
                ctx = ctx.with_assumption(s);
            }
        }
    }
    ctx
}

fn evaluate_quad_object(
    obj: &serde_json::Map<String, Value>,
    fallback_id: &str,
    policy: &CatuskotiPolicy,
) -> Result<ItemEvaluation, String> {
    let id = obj
        .get("id")
        .or_else(|| obj.get("target"))
        .or_else(|| obj.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(fallback_id)
        .to_string();

    let ctx = build_context_from_obj(obj, "epistemic_eval");
    let pos = obj
        .get("positive")
        .or_else(|| obj.get("positive_evidence"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0) as f32;
    let neg = obj
        .get("negative")
        .or_else(|| obj.get("negative_evidence"))
        .and_then(Value::as_f64)
        .unwrap_or(0.0) as f32;
    let frame = obj
        .get("frame")
        .or_else(|| obj.get("frame_coherence"))
        .and_then(Value::as_f64)
        .unwrap_or(1.0) as f32;

    let mut quad = EpistemicQuadruple::with_values(pos, neg, frame, ctx)?;
    if let Some(w) = obj.get("frame_witness").and_then(Value::as_str) {
        if !w.trim().is_empty() {
            quad.frame_witness = Some(w.to_string());
        }
    }

    if let Some(preds_val) = obj
        .get("required_predicates")
        .or_else(|| obj.get("predicates"))
    {
        if let Some(arr) = preds_val.as_array() {
            let owned: Vec<String> = arr
                .iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect();
            let refs: Vec<&str> = owned.iter().map(String::as_str).collect();
            quad.assess_frame(&refs);
        }
    }

    if let Some(k0b_val) = obj
        .get("k0b")
        .or_else(|| obj.get("causal_interaction_failure"))
    {
        if !k0b_val.is_null() {
            if let Ok(failure) = serde_json::from_value::<FrameFailure>(k0b_val.clone()) {
                quad.causal_interaction_failure = Some(failure);
                quad.frame_coherence = 0.0;
            } else if let Ok(spec) = serde_json::from_value::<K0bSpec>(k0b_val.clone()) {
                let refs: Vec<&str> = spec.interaction.iter().map(String::as_str).collect();
                let witness = if spec.witness.trim().is_empty() {
                    format!(
                        "Causal decomposition failure: dichotomy {} vs {}",
                        spec.dichotomy.0, spec.dichotomy.1
                    )
                } else {
                    spec.witness
                };
                quad.set_causal_interaction_failure(
                    (&spec.dichotomy.0, &spec.dichotomy.1),
                    &refs,
                    &witness,
                );
            }
        }
    }

    Ok(summarize_status(id, &quad, policy))
}

fn summarize_status(
    id: String,
    quad: &EpistemicQuadruple,
    policy: &CatuskotiPolicy,
) -> ItemEvaluation {
    let status = quad.evaluate_status_with_policy(policy);
    let status_code = status.status_code().to_string();
    let domain = quad.context.domain.clone();

    match status {
        EpistemicStatus::Resolved {
            corner,
            confidence,
            margin_gap,
        } => ItemEvaluation {
            id,
            domain,
            status_code,
            kind: "Resolved".to_string(),
            corner: Some(corner.code().to_string()),
            positive_evidence: quad.positive_evidence,
            negative_evidence: quad.negative_evidence,
            frame_coherence: quad.frame_coherence,
            confidence: Some(confidence),
            margin_gap: Some(margin_gap),
            reason: None,
        },
        EpistemicStatus::Unresolved {
            reason, margin_gap, ..
        } => ItemEvaluation {
            id,
            domain,
            status_code,
            kind: "Unresolved".to_string(),
            corner: None,
            positive_evidence: quad.positive_evidence,
            negative_evidence: quad.negative_evidence,
            frame_coherence: quad.frame_coherence,
            confidence: None,
            margin_gap: Some(margin_gap),
            reason: Some(reason),
        },
        EpistemicStatus::RejectFrame(failure) => ItemEvaluation {
            id,
            domain,
            status_code,
            kind: "RejectFrame".to_string(),
            corner: None,
            positive_evidence: quad.positive_evidence,
            negative_evidence: quad.negative_evidence,
            frame_coherence: quad.frame_coherence,
            confidence: None,
            margin_gap: None,
            reason: Some(failure.explanatory_witness().to_string()),
        },
    }
}

fn build_sim_quadruple(acc: &SimTargetAccum) -> EpistemicQuadruple {
    let ctx = Context::new(if acc.domain.trim().is_empty() {
        "sim_ledger"
    } else {
        acc.domain.as_str()
    });
    let mut quad = EpistemicQuadruple::new(ctx);

    if acc.explicit_k3 || (acc.kept_count > 0 && acc.failed_count > 0) {
        // Keep both streams above tau_evidence (0.50) and separated by >= 0.06
        // so EpistemicQuadruple::evaluate_status() cleanly resolves K3 rather than
        // abstaining on the near-equal diagonal boundary (epsilon = 0.05).
        let mut pos = (0.72 + 0.04 * (acc.kept_count.max(1).min(5) as f32)).min(0.92);
        let mut neg = (0.62 + 0.04 * (acc.failed_count.max(1).min(5) as f32)).min(0.84);
        if (pos - neg).abs() < 0.06 {
            if acc.kept_count >= acc.failed_count {
                neg = (pos - 0.08).max(0.56);
            } else {
                pos = (neg - 0.08).max(0.56);
            }
        }
        quad.positive_evidence = pos;
        quad.negative_evidence = neg;
    } else if acc.kept_count > 0 {
        for _ in 0..acc.kept_count.min(6) {
            quad.add_positive(0.85);
        }
    } else if acc.failed_count > 0 {
        for _ in 0..acc.failed_count.min(6) {
            quad.add_negative(0.85);
        }
    } else if acc.explicit_k4 {
        quad.add_positive(0.08);
        quad.add_negative(0.04);
    }

    quad
}

fn evaluate_sim_records(
    records: &[Value],
    cutoff_epoch: Option<f64>,
    include_tool_failures: bool,
    policy: &CatuskotiPolicy,
) -> Result<Vec<ItemEvaluation>, String> {
    let mut targets: BTreeMap<String, SimTargetAccum> = BTreeMap::new();
    let mut extra_evals: Vec<ItemEvaluation> = Vec::new();

    for (idx, val) in records.iter().enumerate() {
        let Some(obj) = val.as_object() else {
            continue;
        };

        if let Some(cutoff) = cutoff_epoch {
            if let Some(ts_val) = obj.get("ts").or_else(|| obj.get("ts_epoch")) {
                if let Some(ts_epoch) = parse_timestamp_epoch(ts_val) {
                    if ts_epoch < cutoff {
                        continue;
                    }
                }
            }
        }

        // Support pre-aggregated SIM rule pair objects directly
        if obj.contains_key("kept_count") || obj.contains_key("failed_count") {
            let raw_target = obj
                .get("target")
                .or_else(|| obj.get("id"))
                .or_else(|| obj.get("domain"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            let key = if raw_target.is_empty() {
                format!("pair-{idx}")
            } else {
                raw_target.to_lowercase()
            };
            let domain = obj
                .get("domain")
                .and_then(Value::as_str)
                .unwrap_or("sim_ledger")
                .to_string();
            let kept = obj.get("kept_count").and_then(Value::as_u64).unwrap_or(0) as usize;
            let failed = obj.get("failed_count").and_then(Value::as_u64).unwrap_or(0) as usize;
            let explicit_k3 = obj
                .get("contradiction")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let entry = targets.entry(key).or_insert_with(|| SimTargetAccum {
                sample_target: raw_target.to_string(),
                domain: domain.clone(),
                ..Default::default()
            });
            entry.kept_count += kept;
            entry.failed_count += failed;
            entry.explicit_k3 |= explicit_k3;
            continue;
        }

        let cat_marker = obj
            .get("catuskoti")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let has_contradiction_flag = obj
            .get("contradiction")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let row_id = obj
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("sim-row-{idx}"));

        // Explicit K0a / K0b frame-failure markers on a SIM row
        if cat_marker == "k0a"
            || obj
                .get("frame_coherence")
                .and_then(Value::as_f64)
                .is_some_and(|f| f < policy.tau_frame as f64)
            || obj.contains_key("missing_predicates")
        {
            let ctx = build_context_from_obj(obj, "sim_ledger");
            let frame = obj
                .get("frame_coherence")
                .and_then(Value::as_f64)
                .unwrap_or(0.0) as f32;
            let mut quad = EpistemicQuadruple::with_values(0.0, 0.0, frame.clamp(0.0, 1.0), ctx)?;
            if let Some(w) = obj.get("frame_witness").and_then(Value::as_str) {
                quad.frame_witness = Some(w.to_string());
            } else if let Some(Value::Array(missing)) = obj.get("missing_predicates") {
                let preds: Vec<&str> = missing.iter().filter_map(Value::as_str).collect();
                quad.frame_witness = Some(format!(
                    "Missing ontology predicates: [{}]",
                    preds.join(", ")
                ));
            }
            extra_evals.push(summarize_status(row_id, &quad, policy));
            continue;
        }
        if cat_marker == "k0b" || obj.contains_key("causal_interaction_failure") {
            let ctx = build_context_from_obj(obj, "sim_ledger");
            let mut quad = EpistemicQuadruple::new(ctx);
            quad.set_causal_interaction_failure(
                ("cause_a", "cause_b"),
                &["cause_a", "cause_b", "interaction"],
                obj.get("frame_witness")
                    .and_then(Value::as_str)
                    .unwrap_or("Empirical decomposition failure flagged in SIM row"),
            );
            extra_evals.push(summarize_status(row_id, &quad, policy));
            continue;
        }

        let ev = obj
            .get("event")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let status = obj
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let raw_target = obj
            .get("target")
            .or_else(|| obj.get("domain"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let target_key = raw_target.to_ascii_lowercase();
        let domain = obj
            .get("domain")
            .and_then(Value::as_str)
            .unwrap_or("sim_ledger")
            .to_string();

        let explicit_k3 = has_contradiction_flag
            || matches!(cat_marker.as_str(), "both" | "contradiction" | "k3");
        let explicit_k4 = matches!(cat_marker.as_str(), "neither" | "agnostic" | "k4");

        if !target_key.is_empty() {
            let entry = targets
                .entry(target_key)
                .or_insert_with(|| SimTargetAccum {
                    sample_target: raw_target.to_string(),
                    domain: domain.clone(),
                    ..Default::default()
                });
            if ev == "experiment" && status == "kept" {
                entry.kept_count += 1;
            } else if (ev == "experiment" && matches!(status.as_str(), "failed" | "reverted"))
                || (include_tool_failures && ev == "tool_failure")
            {
                entry.failed_count += 1;
            }
            if explicit_k3 {
                entry.explicit_k3 = true;
            }
            if explicit_k4 {
                entry.explicit_k4 = true;
            }
        } else if explicit_k3 || explicit_k4 {
            let acc = SimTargetAccum {
                sample_target: row_id.clone(),
                domain,
                explicit_k3,
                explicit_k4,
                ..Default::default()
            };
            let quad = build_sim_quadruple(&acc);
            extra_evals.push(summarize_status(row_id, &quad, policy));
        }
    }

    let mut evals = Vec::with_capacity(targets.len() + extra_evals.len());
    for (key, acc) in targets {
        // Skip targets that had neither kept/failed observations nor explicit Catuskoti markers
        if acc.kept_count == 0
            && acc.failed_count == 0
            && !acc.explicit_k3
            && !acc.explicit_k4
        {
            continue;
        }
        let quad = build_sim_quadruple(&acc);
        let id = if acc.sample_target.is_empty() {
            key
        } else {
            acc.sample_target.clone()
        };
        evals.push(summarize_status(id, &quad, policy));
    }
    evals.extend(extra_evals);
    Ok(evals)
}

fn tally_counts(evals: &[ItemEvaluation]) -> StatusCounts {
    let mut counts = StatusCounts::default();
    for item in evals {
        match item.status_code.as_str() {
            "K1" => counts.k1 += 1,
            "K2" => counts.k2 += 1,
            "K3" => counts.k3 += 1,
            "K4" => counts.k4 += 1,
            "K0a" => counts.k0a += 1,
            "K0b" => counts.k0b += 1,
            _ => counts.unresolved += 1,
        }
    }
    counts
}

fn main() -> ExitCode {
    let mut input_path: Option<String> = None;
    let mut mode = InputMode::Auto;
    let mut cutoff_epoch: Option<f64> = None;
    let mut include_tool_failures = true;
    let mut summary_only = false;
    let mut gate_mode = false;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--input" | "-i" => {
                let Some(p) = args.next() else {
                    parse_usage_exit("--input requires a path");
                };
                input_path = Some(p);
            }
            "--mode" | "-m" => {
                let Some(m) = args.next() else {
                    parse_usage_exit("--mode requires auto|sim|quads");
                };
                mode = match m.as_str() {
                    "auto" => InputMode::Auto,
                    "sim" => InputMode::Sim,
                    "quads" | "quad" | "quadruples" => InputMode::Quads,
                    other => parse_usage_exit(&format!("unknown --mode '{other}'")),
                };
            }
            "--cutoff-epoch" => {
                let Some(v) = args.next() else {
                    parse_usage_exit("--cutoff-epoch requires a float");
                };
                cutoff_epoch = Some(
                    v.parse::<f64>()
                        .unwrap_or_else(|_| parse_usage_exit("invalid --cutoff-epoch")),
                );
            }
            "--no-tool-failures" => {
                include_tool_failures = false;
            }
            "--summary-only" => {
                summary_only = true;
            }
            "--gate" => {
                gate_mode = true;
            }
            "--json" => {
                // Default output is JSON; accepted for CLI compatibility.
            }
            "--help" | "-h" => {
                println!(
                    "wm-catuskoti-eval — Evaluate epistemic quadruples or SIM rows via wm_gen3_core::catuskoti::EpistemicQuadruple::evaluate_status()"
                );
                println!(
                    "usage: wm-catuskoti-eval [--input PATH|-] [--mode auto|sim|quads] [--cutoff-epoch SEC] [--no-tool-failures] [--summary-only] [--gate] [--json]"
                );
                return ExitCode::SUCCESS;
            }
            other if other.starts_with('-') && other != "-" => {
                parse_usage_exit(&format!("unknown flag '{other}'"));
            }
            pos_arg => {
                if input_path.is_none() {
                    input_path = Some(pos_arg.to_string());
                } else {
                    parse_usage_exit(&format!("unexpected positional argument '{pos_arg}'"));
                }
            }
        }
    }

    let raw = match input_path.as_deref() {
        None | Some("-") => {
            let mut buf = String::new();
            if let Err(e) = io::stdin().read_to_string(&mut buf) {
                eprintln!("error reading stdin: {e}");
                return ExitCode::from(1);
            }
            buf
        }
        Some(path) => match fs::read_to_string(path) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("error reading '{path}': {e}");
                return ExitCode::from(1);
            }
        },
    };

    let records = match parse_input_records(&raw) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("error parsing input: {e}");
            return ExitCode::from(1);
        }
    };

    let effective_mode = match mode {
        InputMode::Auto => {
            let has_quad = records
                .iter()
                .filter_map(Value::as_object)
                .any(is_quad_object);
            if has_quad {
                InputMode::Quads
            } else {
                InputMode::Sim
            }
        }
        other => other,
    };

    let policy = CatuskotiPolicy::default();
    let evals = match effective_mode {
        InputMode::Quads => {
            let mut out = Vec::with_capacity(records.len());
            for (idx, val) in records.iter().enumerate() {
                let Some(obj) = val.as_object() else {
                    continue;
                };
                match evaluate_quad_object(obj, &format!("quad-{idx}"), &policy) {
                    Ok(ev) => out.push(ev),
                    Err(e) => {
                        eprintln!("error evaluating quadruple #{idx}: {e}");
                        return ExitCode::from(1);
                    }
                }
            }
            out
        }
        InputMode::Sim | InputMode::Auto => {
            match evaluate_sim_records(&records, cutoff_epoch, include_tool_failures, &policy) {
                Ok(ev) => ev,
                Err(e) => {
                    eprintln!("error evaluating SIM records: {e}");
                    return ExitCode::from(1);
                }
            }
        }
    };

    let counts = tally_counts(&evals);
    let blocked = counts.k3 > 0 || counts.k0a > 0 || counts.k0b > 0;
    let contradictions = counts.k3;
    let total = evals.len();
    let report = EvalReport {
        schema: "wm-catuskoti-eval/1.0",
        mode: match effective_mode {
            InputMode::Quads => "quads",
            InputMode::Sim | InputMode::Auto => "sim",
        },
        total,
        counts,
        gate_pass: !blocked,
        blocked,
        contradictions,
        statuses: if summary_only { Vec::new() } else { evals },
    };

    match serde_json::to_string(&report) {
        Ok(json_out) => println!("{json_out}"),
        Err(e) => {
            eprintln!("error serializing output: {e}");
            return ExitCode::from(1);
        }
    }

    if gate_mode && blocked {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    }
}

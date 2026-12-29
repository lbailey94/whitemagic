//! Native Rust CPU inference engine for Wave 6B's `forseti_slot_gate_f32.onnx`.
//!
//! Executes the 528,132-parameter residual MLP (`[B, 1540] -> [B, 4]`) via
//! `ort 2.0.0-rc.15` on CPU and emits calibrated [`SlotGateVerdict`]s directly
//! consumable by [`crate::slot_supersession::SlotLedger::ingest_with_gate`].
//!
//! Pure feature-engineering helpers (`forseti_lexical_features`,
//! `build_forseti_feature_vector`, `softmax_temperature`, `verdict_from_logits`)
//! require zero ONNX runtime and compile under `--no-default-features`.

use std::collections::HashSet;
use std::path::PathBuf;

use crate::evidence::Domain;
use crate::slot_supersession::{SlotGateLabel, SlotGateVerdict};

/// BGE-small-en-v1.5 CLS embedding dimensionality.
pub const FORSETI_EMBED_DIM: usize = 384;
/// Number of appended lexical/domain guard features.
pub const FORSETI_LEX_DIM: usize = 4;
/// Total model input width: `[u(384), v(384), |u-v|(384), u*v(384), lex(4)]`.
pub const FORSETI_INPUT_DIM: usize = FORSETI_EMBED_DIM * 4 + FORSETI_LEX_DIM;
/// Calibrated softmax temperature (`T* = 0.15`) matching Wave 6B evaluation.
pub const FORSETI_DEFAULT_TEMP_CAL: f32 = 0.15;
/// Canonical class order matching `forseti_slot_bridge.py::LABELS`.
pub const FORSETI_LABELS: [SlotGateLabel; 4] = [
    SlotGateLabel::Supersedes,
    SlotGateLabel::Confirms,
    SlotGateLabel::DomainGuard,
    SlotGateLabel::Unrelated,
];

const NEG_CUES: &[&str] = &[
    "no longer",
    "instead",
    "scratch",
    "shifted",
    "moved",
    "migrated",
    "correction",
    "away from",
    "rather than",
    "transitioned",
    "cutover",
    "new ",
];

/// Compute the 4 lexical + epistemic-domain features matching
/// `forseti_slot_bridge.py::lexical_features`:
/// `[same_domain, token_jaccard, numeric_mismatch, has_negation_cue]`.
#[must_use]
pub fn forseti_lexical_features(
    existing_text: &str,
    incoming_text: &str,
    existing_domain: Domain,
    incoming_domain: Domain,
) -> [f32; FORSETI_LEX_DIM] {
    let t1 = alnum_dollar_tokens(existing_text);
    let t2 = alnum_dollar_tokens(incoming_text);
    let inter = t1.intersection(&t2).count();
    let union = t1.union(&t2).count().max(1);
    let jaccard = inter as f32 / union as f32;

    let n1 = digit_runs(existing_text);
    let n2 = digit_runs(incoming_text);
    let num_mismatch = if !n1.is_empty() && !n2.is_empty() && n1 != n2 {
        1.0
    } else {
        0.0
    };

    let low2 = incoming_text.to_ascii_lowercase();
    let has_neg = if NEG_CUES.iter().any(|cue| low2.contains(cue)) {
        1.0
    } else {
        0.0
    };

    [
        if existing_domain == incoming_domain {
            1.0
        } else {
            0.0
        },
        jaccard,
        num_mismatch,
        has_neg,
    ]
}

fn alnum_dollar_tokens(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        let low = ch.to_ascii_lowercase();
        if low.is_ascii_alphanumeric() || low == '$' {
            cur.push(low);
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

fn digit_runs(text: &str) -> HashSet<String> {
    let mut out = HashSet::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            cur.push(ch);
        } else if !cur.is_empty() {
            out.insert(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.insert(cur);
    }
    out
}

/// Assemble `[u, v, |u - v|, u * v, lex]` into a flat 1,540-element `f32` vector.
pub fn build_forseti_feature_vector(
    u: &[f32],
    v: &[f32],
    lex: [f32; FORSETI_LEX_DIM],
) -> Result<[f32; FORSETI_INPUT_DIM], String> {
    if u.len() != FORSETI_EMBED_DIM || v.len() != FORSETI_EMBED_DIM {
        return Err(format!(
            "forseti: expected {FORSETI_EMBED_DIM}-d embeddings, got u={} v={}",
            u.len(),
            v.len()
        ));
    }
    let mut feat = [0.0f32; FORSETI_INPUT_DIM];
    let mut i = 0usize;
    while i < FORSETI_EMBED_DIM {
        let ui = u[i];
        let vi = v[i];
        feat[i] = ui;
        feat[FORSETI_EMBED_DIM + i] = vi;
        feat[FORSETI_EMBED_DIM * 2 + i] = (ui - vi).abs();
        feat[FORSETI_EMBED_DIM * 3 + i] = ui * vi;
        i += 1;
    }
    feat[FORSETI_EMBED_DIM * 4..].copy_from_slice(&lex);
    Ok(feat)
}

/// Compute temperature-calibrated softmax probabilities matching `ForsetiSlotGateNumpy`.
#[must_use]
pub fn softmax_temperature(logits: [f32; 4], temp_cal: f32) -> [f32; 4] {
    let t = temp_cal.max(1e-4);
    let scaled = [logits[0] / t, logits[1] / t, logits[2] / t, logits[3] / t];
    let max_val = scaled.iter().copied().fold(f32::NEG_INFINITY, f32::max);
    let exps = [
        (scaled[0] - max_val).exp(),
        (scaled[1] - max_val).exp(),
        (scaled[2] - max_val).exp(),
        (scaled[3] - max_val).exp(),
    ];
    let denom = (exps[0] + exps[1] + exps[2] + exps[3]).max(1e-12);
    [
        exps[0] / denom,
        exps[1] / denom,
        exps[2] / denom,
        exps[3] / denom,
    ]
}

/// Construct a calibrated [`SlotGateVerdict`] from raw 4-class logits.
#[must_use]
pub fn verdict_from_logits(
    logits: [f32; 4],
    temp_cal: f32,
    latency_us: u64,
    model_id: impl Into<String>,
) -> SlotGateVerdict {
    let probs = softmax_temperature(logits, temp_cal);
    let mut best_idx = 0usize;
    let mut best_prob = probs[0];
    for (idx, &p) in probs.iter().enumerate().skip(1) {
        if p > best_prob {
            best_prob = p;
            best_idx = idx;
        }
    }
    SlotGateVerdict {
        label: FORSETI_LABELS[best_idx],
        confidence: best_prob,
        probs,
        latency_us,
        model_id: model_id.into(),
        temp_cal,
    }
}

/// Locate `forseti_slot_gate_f32.onnx` across explicit env override and local model paths.
#[must_use]
pub fn default_forseti_onnx_path() -> Option<PathBuf> {
    if let Ok(explicit) = std::env::var("WM_FORSETI_ONNX") {
        let trimmed = explicit.trim();
        if !trimmed.is_empty() {
            let p = PathBuf::from(trimmed);
            if p.is_file() {
                return Some(p);
            }
        }
    }
    if let Ok(home) = std::env::var("HOME") {
        let home_dir = PathBuf::from(home);
        let candidates = [
            home_dir.join(".local/share/whitemagic/models/forseti/forseti_slot_gate_f32.onnx"),
            home_dir.join(
                "SharedWorkspace/drafts/hf_credits_exec_dec21/wave6b_forseti_out/forseti_slot_gate_f32.onnx",
            ),
        ];
        for cand in candidates {
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    let mut repo_model = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    repo_model.pop();
    repo_model.pop();
    repo_model.push("models/forseti_slot_gate_f32.onnx");
    if repo_model.is_file() {
        return Some(repo_model);
    }
    None
}

#[cfg(any(feature = "forseti-onnx", feature = "fastembed"))]
mod runtime {
    use std::path::Path;
    use std::sync::{Mutex, PoisonError};
    use std::time::Instant;

    use ort::environment::Environment;
    use ort::session::Session;
    use ort::session::builder::GraphOptimizationLevel;
    use ort::value::Tensor;

    use super::{
        FORSETI_DEFAULT_TEMP_CAL, FORSETI_INPUT_DIM, build_forseti_feature_vector,
        forseti_lexical_features, verdict_from_logits,
    };
    use crate::evidence::Domain;
    use crate::slot_supersession::SlotGateVerdict;

    static SHARED_ORT_ENV: Mutex<Option<Environment>> = Mutex::new(None);

    /// Return the process-wide shared `ort` [`Environment`] so `fastembed` and
    /// `ForsetiSlotGateEngine` coexist safely in the same process.
    pub fn shared_ort_environment() -> Result<Environment, String> {
        let mut guard = SHARED_ORT_ENV
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(env) = guard.as_ref() {
            return Ok(env.clone());
        }
        let env = ort::init()
            .with_name("whitemagic-gen3")
            .build()
            .map_err(|e| format!("forseti: ort::init().build() failed: {e}"))?;
        *guard = Some(env.clone());
        Ok(env)
    }

    /// Native Rust `ort 2.0.0-rc.15` CPU inference session for `forseti_slot_gate_f32.onnx`.
    pub struct ForsetiSlotGateEngine {
        session: Session,
        model_id: String,
        temp_cal: f32,
    }

    impl ForsetiSlotGateEngine {
        /// Load `forseti_slot_gate_f32.onnx` from disk using the shared CPU `ort` environment.
        pub fn load(onnx_path: &Path) -> Result<Self, String> {
            let env = shared_ort_environment()?;
            Self::load_with_environment(onnx_path, &env)
        }

        /// Load `forseti_slot_gate_f32.onnx` from disk using a caller-supplied [`Environment`].
        pub fn load_with_environment(onnx_path: &Path, env: &Environment) -> Result<Self, String> {
            if !onnx_path.is_file() {
                return Err(format!(
                    "forseti: ONNX model file not found: {}",
                    onnx_path.display()
                ));
            }
            let session = Session::builder(env)
                .map_err(|e| format!("forseti: Session::builder failed: {e}"))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| format!("forseti: optimization level failed: {e}"))?
                .with_intra_threads(1)
                .map_err(|e| format!("forseti: intra threads failed: {e}"))?
                .commit_from_file(onnx_path)
                .map_err(|e| {
                    format!(
                        "forseti: commit_from_file({}) failed: {e}",
                        onnx_path.display()
                    )
                })?;

            let model_id = onnx_path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("forseti_slot_gate_f32.onnx")
                .to_string();

            Ok(Self {
                session,
                model_id,
                temp_cal: FORSETI_DEFAULT_TEMP_CAL,
            })
        }

        /// Load `forseti_slot_gate_f32.onnx` from an in-memory byte slice.
        pub fn load_from_memory(bytes: &[u8], model_id: impl Into<String>) -> Result<Self, String> {
            let env = shared_ort_environment()?;
            let session = Session::builder(&env)
                .map_err(|e| format!("forseti: Session::builder failed: {e}"))?
                .with_optimization_level(GraphOptimizationLevel::Level3)
                .map_err(|e| format!("forseti: optimization level failed: {e}"))?
                .with_intra_threads(1)
                .map_err(|e| format!("forseti: intra threads failed: {e}"))?
                .commit_from_memory(bytes)
                .map_err(|e| format!("forseti: commit_from_memory failed: {e}"))?;
            Ok(Self {
                session,
                model_id: model_id.into(),
                temp_cal: FORSETI_DEFAULT_TEMP_CAL,
            })
        }

        /// Override the calibrated softmax temperature (default `0.15`).
        #[must_use]
        pub fn with_temp_cal(mut self, temp_cal: f32) -> Self {
            self.temp_cal = temp_cal;
            self
        }

        #[must_use]
        pub fn model_id(&self) -> &str {
            &self.model_id
        }

        #[must_use]
        pub fn temp_cal(&self) -> f32 {
            self.temp_cal
        }

        /// Run batched forward pass (`[B, 1540] -> [B, 4]` raw logits) on CPU.
        pub fn predict_logits_batch(
            &mut self,
            batch: &[[f32; FORSETI_INPUT_DIM]],
        ) -> Result<Vec<[f32; 4]>, String> {
            if batch.is_empty() {
                return Ok(Vec::new());
            }
            let b = batch.len();
            let mut flat = Vec::with_capacity(b * FORSETI_INPUT_DIM);
            for row in batch {
                flat.extend_from_slice(row);
            }
            let input_tensor =
                Tensor::from_array(([b, FORSETI_INPUT_DIM], flat.into_boxed_slice()))
                    .map_err(|e| format!("forseti: Tensor::from_array failed: {e}"))?;
            let outputs = self
                .session
                .run(ort::inputs!["features" => input_tensor])
                .map_err(|e| format!("forseti: session.run failed: {e}"))?;
            let logits_val = outputs
                .get("logits")
                .ok_or_else(|| "forseti: missing 'logits' output tensor".to_string())?;
            let (shape, data) = logits_val
                .try_extract_tensor::<f32>()
                .map_err(|e| format!("forseti: extract 'logits' failed: {e}"))?;
            if **shape != [b as i64, 4] || data.len() != b * 4 {
                return Err(format!(
                    "forseti: unexpected logits shape {:?} (expected [{b}, 4])",
                    &**shape
                ));
            }
            let mut out = Vec::with_capacity(b);
            for chunk in data.chunks_exact(4) {
                out.push([chunk[0], chunk[1], chunk[2], chunk[3]]);
            }
            Ok(out)
        }

        /// Score a single prebuilt 1,540-d feature vector into a calibrated [`SlotGateVerdict`].
        pub fn score_features(
            &mut self,
            features: &[f32; FORSETI_INPUT_DIM],
        ) -> Result<SlotGateVerdict, String> {
            let t0 = Instant::now();
            let logits = self.predict_logits_batch(std::slice::from_ref(features))?[0];
            let latency_us = t0.elapsed().as_micros().min(u64::MAX as u128) as u64;
            Ok(verdict_from_logits(
                logits,
                self.temp_cal,
                latency_us,
                self.model_id.clone(),
            ))
        }

        /// Construct features from raw texts, epistemic domains, and 384-d embeddings,
        /// then emit a calibrated [`SlotGateVerdict`].
        pub fn score_embeddings(
            &mut self,
            existing_text: &str,
            incoming_text: &str,
            existing_domain: Domain,
            incoming_domain: Domain,
            u: &[f32],
            v: &[f32],
        ) -> Result<SlotGateVerdict, String> {
            let lex = forseti_lexical_features(
                existing_text,
                incoming_text,
                existing_domain,
                incoming_domain,
            );
            let feat = build_forseti_feature_vector(u, v, lex)?;
            self.score_features(&feat)
        }
    }
}

#[cfg(any(feature = "forseti-onnx", feature = "fastembed"))]
pub use runtime::{ForsetiSlotGateEngine, shared_ort_environment};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexical_features_and_vector_builder_match_bridge_spec() {
        let lex = forseti_lexical_features(
            "Baseline directory places Alice in Seattle for her city.",
            "Update from HR — drop Seattle; Austin is Alice's new city.",
            Domain::World,
            Domain::World,
        );
        assert_eq!(lex[0], 1.0); // same domain
        assert!(lex[1] > 0.1 && lex[1] < 0.8); // partial jaccard overlap
        assert_eq!(lex[2], 0.0); // no numeric mismatch
        assert_eq!(lex[3], 1.0); // contains "new "

        let u = [0.25f32; FORSETI_EMBED_DIM];
        let v = [-0.25f32; FORSETI_EMBED_DIM];
        let feat = build_forseti_feature_vector(&u, &v, lex).expect("build 1540-d vector");
        assert_eq!(feat[0], 0.25);
        assert_eq!(feat[FORSETI_EMBED_DIM], -0.25);
        assert!((feat[FORSETI_EMBED_DIM * 2] - 0.5).abs() < 1e-6);
        assert!((feat[FORSETI_EMBED_DIM * 3] - (-0.0625)).abs() < 1e-6);
        assert_eq!(&feat[FORSETI_EMBED_DIM * 4..], &lex);
    }

    #[test]
    fn verdict_from_logits_respects_calibrated_temperature() {
        let v = verdict_from_logits([2.0, 0.5, -1.0, -2.0], 0.15, 420, "forseti.onnx");
        assert_eq!(v.label, SlotGateLabel::Supersedes);
        assert!(v.confidence > 0.999);
        let sum: f32 = v.probs.iter().sum();
        assert!((sum - 1.0).abs() < 1e-5);
    }

    #[cfg(any(feature = "forseti-onnx", feature = "fastembed"))]
    #[test]
    fn ort_engine_matches_numpy_parity_and_drives_slot_ledger() {
        use crate::slot_supersession::{
            FORSETI_DEFAULT_THRESHOLD, HybridIngestOutcome, SlotLedger,
        };
        use serde::Deserialize;

        #[derive(Deserialize)]
        struct ParityCase {
            features: Vec<f32>,
            numpy_logits: [f32; 4],
            numpy_probs: [f32; 4],
            expected_label: String,
        }

        #[derive(Deserialize)]
        struct ParityFixture {
            temp_cal: f32,
            cases: Vec<ParityCase>,
        }

        let fixture_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let fixture_onnx = fixture_dir.join("forseti_slot_gate_f32.onnx");
        let onnx_path = std::env::var("WM_FORSETI_ONNX")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|p| p.is_file())
            .or_else(|| fixture_onnx.is_file().then_some(fixture_onnx))
            .or_else(default_forseti_onnx_path)
            .expect(
                "forseti_slot_gate_f32.onnx must exist in tests/fixtures/, locally, or via WM_FORSETI_ONNX",
            );
        let fixture_path = fixture_dir.join("forseti_parity_vectors.json");
        let fixture_raw =
            std::fs::read_to_string(&fixture_path).expect("read forseti_parity_vectors.json");
        let fixture: ParityFixture =
            serde_json::from_str(&fixture_raw).expect("parse parity fixture");

        let mut engine = ForsetiSlotGateEngine::load(&onnx_path)
            .expect("load forseti_slot_gate_f32.onnx")
            .with_temp_cal(fixture.temp_cal);

        let batch: Vec<[f32; FORSETI_INPUT_DIM]> = fixture
            .cases
            .iter()
            .map(|c| {
                c.features
                    .as_slice()
                    .try_into()
                    .expect("1540-d parity vector")
            })
            .collect();

        let rust_logits_batch = engine
            .predict_logits_batch(&batch)
            .expect("batched ort inference");
        assert_eq!(rust_logits_batch.len(), fixture.cases.len());

        let mut max_logit_diff = 0.0f32;
        let mut max_prob_diff = 0.0f32;
        for (idx, (case, &rust_logits)) in fixture.cases.iter().zip(&rust_logits_batch).enumerate()
        {
            let single = engine
                .score_features(&batch[idx])
                .expect("single-sample ort inference");
            for (c, &rust_logit) in rust_logits.iter().enumerate() {
                max_logit_diff = max_logit_diff.max((rust_logit - case.numpy_logits[c]).abs());
                max_prob_diff = max_prob_diff.max((single.probs[c] - case.numpy_probs[c]).abs());
            }
            let expected_lbl = match case.expected_label.as_str() {
                "supersedes" => SlotGateLabel::Supersedes,
                "confirms" => SlotGateLabel::Confirms,
                "domain_guard" => SlotGateLabel::DomainGuard,
                "unrelated" => SlotGateLabel::Unrelated,
                other => panic!("unexpected label {other}"),
            };
            assert_eq!(single.label, expected_lbl, "label mismatch on vector {idx}");
        }
        println!(
            "forseti_rust_ort_parity: vectors={} max_logit_diff={:.3e} max_prob_diff={:.3e}",
            fixture.cases.len(),
            max_logit_diff,
            max_prob_diff
        );
        assert!(
            max_logit_diff < 1e-3,
            "Rust ort vs Python numpy max_logit_diff={max_logit_diff} >= 1e-3"
        );
        assert!(
            max_prob_diff < 1e-3,
            "Rust ort vs Python numpy max_prob_diff={max_prob_diff} >= 1e-3"
        );

        // Verify live SlotLedger::ingest_with_gate domain guard with an ort-emitted verdict.
        let mut ledger = SlotLedger::new();
        ledger.ingest_structured(
            "r1",
            "alice",
            "city",
            "Seattle",
            "hr_dir",
            Domain::World,
            "2026-01-01",
            None,
            "2026-01-01T09:00:00Z",
            None,
            false,
        );
        let verdict = engine.score_features(&batch[0]).expect("score vector 0");
        let outcome = ledger.ingest_with_gate(
            "r_cross",
            "Rumor: drop Seattle, Alice calls Zurich home now.",
            Some("Zurich"),
            "chat_rumor",
            Domain::Reported,
            "2026-01-05",
            None,
            "2026-01-05T09:00:00Z",
            Some("r1"),
            Some(&verdict),
            FORSETI_DEFAULT_THRESHOLD,
        );
        assert!(matches!(
            outcome,
            HybridIngestOutcome::GateBlockedCrossDomain {
                incoming_domain: Domain::Reported,
                existing_domain: Domain::World,
                ..
            }
        ));
    }
}

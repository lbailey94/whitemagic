//! Streaming entity-attribute slot supersession policy (`wm-aml-mini` prototype).
//!
//! Generalizes [`crate::branch_supersession`] from `branch=`/`commit=` tags to arbitrary
//! `(subject, predicate)` slots in streaming `Add`/`Search` workflows while preserving:
//! 1. **Immutable epistemic domains** ([`crate::evidence::Domain`]): `Reported` and
//!    `Simulated` records can never supersede `World` or `System` records.
//! 2. **Strict causal boundary**: queries at `known_at` never observe records with
//!    `recorded_at > known_at`.
//! 3. **Deterministic resolution**: delegates final answer / conflict / insufficient
//!    decisions to [`crate::answer_contract::process`] — retrieval similarity never
//!    overrides a `supersedes` edge.

use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::answer_contract::{Decision, Output, process as resolve_contract};
use crate::evidence::Domain;
use crate::ops::Hit;
use crate::temporal::parse_instant;

/// Canonical normalized entity-attribute slot key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SlotKey {
    pub subject: String,
    pub predicate: String,
}

impl SlotKey {
    #[must_use]
    pub fn new(subject: impl AsRef<str>, predicate: impl AsRef<str>) -> Self {
        Self {
            subject: normalize_token(subject.as_ref()),
            predicate: normalize_token(predicate.as_ref()),
        }
    }

    #[must_use]
    pub fn as_id(&self) -> String {
        format!("{}.{}", self.subject, self.predicate)
    }
}

/// Normalize a slot component to lowercase ASCII snake_case.
#[must_use]
pub fn normalize_token(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_sep = false;
    for ch in raw.trim().chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_sep = false;
        } else if !last_sep && !out.is_empty() {
            out.push('_');
            last_sep = true;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    out
}

/// Slot statement extracted deterministically from structured JSON, KV tokens, or text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedSlot {
    pub key: SlotKey,
    pub value: String,
    pub is_explicit_update: bool,
    pub valid_from: Option<String>,
    pub valid_until: Option<String>,
    pub supersedes: Option<String>,
    pub source_method: &'static str,
}

/// Stored bitemporal slot record in [`SlotLedger`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlotRecord {
    pub record_id: String,
    pub key: SlotKey,
    pub value: String,
    pub source_id: String,
    pub domain: Domain,
    pub valid_from: String,
    pub valid_until: Option<String>,
    pub recorded_at: String,
    pub supersedes: Option<String>,
    pub is_explicit_update: bool,
}

/// Outcome of ingesting a statement into [`SlotLedger`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum IngestOutcome {
    Recorded {
        record_id: String,
        slot: String,
        value: String,
        supersedes: Option<String>,
        blocked_cross_domain: bool,
        conflict_candidate: bool,
    },
    SkippedNoSlot,
}

/// Output of [`evaluate_slot_hits`].
#[derive(Debug, Clone)]
pub struct SlotPolicyEvaluation {
    pub hits: Vec<Hit>,
    pub suppressed_record_ids: Vec<u64>,
    pub active_slot_record_ids: Vec<u64>,
}

/// Enforce immutable epistemic-domain supersession rules ([`crate::evidence::Domain`]).
///
/// A record in `incoming` may supersede a record in `existing` only when:
/// - `World` supersedes `World`
/// - `System` supersedes `System`
/// - `Reported` supersedes `Reported` (never `World` or `System`)
/// - `Simulated` supersedes `Simulated` (never `World`, `System`, or `Reported`)
#[must_use]
pub fn can_supersede_domain(incoming: Domain, existing: Domain) -> bool {
    incoming == existing
}

fn clean_value(raw: &str) -> String {
    raw.trim()
        .trim_end_matches(|c: char| matches!(c, '.' | '!' | '?' | ';' | ','))
        .trim()
        .to_string()
}

fn has_update_cue(lower: &str) -> bool {
    const CUES: &[&str] = &[
        " is now ",
        " changed to ",
        " updated to ",
        " switched to ",
        " moved to ",
        " replaced with ",
        " set to ",
        " override ",
        "update ",
        "set ",
    ];
    CUES.iter().any(|cue| lower.contains(cue))
}

/// Deterministically extract a `(subject, predicate, value)` slot from free-form text,
/// `key=value` tokens, or JSON payloads at `$0` cost (zero LLM calls).
#[must_use]
pub fn extract_slot(content: &str) -> Option<ExtractedSlot> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Structured JSON payload.
    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && let Some(obj) = val.as_object()
    {
        let subject = obj.get("subject").and_then(|v| v.as_str());
        let predicate = obj.get("predicate").and_then(|v| v.as_str());
        let value = obj.get("value").and_then(|v| v.as_str());
        if let (Some(s), Some(p), Some(v)) = (subject, predicate, value)
            && !s.trim().is_empty()
            && !p.trim().is_empty()
            && !v.trim().is_empty()
        {
            let supersedes = obj
                .get("supersedes")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let valid_from = obj
                .get("valid_from")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let valid_until = obj
                .get("valid_until")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let is_explicit_update = supersedes.is_some()
                || obj
                    .get("update")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
            return Some(ExtractedSlot {
                key: SlotKey::new(s, p),
                value: v.trim().to_string(),
                is_explicit_update,
                valid_from,
                valid_until,
                supersedes,
                source_method: "json_structured",
            });
        }
    }

    // 2. Explicit `slot:subject.predicate=value` or `subject.predicate=value` token.
    if let Some(slot) = extract_kv_slot(trimmed) {
        return Some(slot);
    }

    // 3. Deterministic natural-language declarative patterns.
    extract_nl_slot(trimmed)
}

fn extract_kv_slot(content: &str) -> Option<ExtractedSlot> {
    for raw_tok in content.split_whitespace() {
        let tok = raw_tok
            .trim_start_matches("slot:")
            .trim_matches(|c: char| matches!(c, ',' | ';' | '(' | ')' | '[' | ']' | '"'));
        let Some((lhs, rhs)) = tok.split_once('=') else {
            continue;
        };
        let value = clean_value(rhs);
        if value.is_empty() || lhs.is_empty() {
            continue;
        }
        // Ignore branch/commit tags handled by branch_supersession.rs.
        let lhs_low = lhs.to_ascii_lowercase();
        if lhs_low == "branch" || lhs_low == "commit" {
            continue;
        }
        if let Some((subj, pred)) = lhs.split_once('.') {
            if !subj.is_empty() && !pred.is_empty() {
                return Some(ExtractedSlot {
                    key: SlotKey::new(subj, pred),
                    value,
                    is_explicit_update: true,
                    valid_from: None,
                    valid_until: None,
                    supersedes: None,
                    source_method: "kv_dot_token",
                });
            }
        }
    }
    None
}

fn extract_nl_slot(trimmed: &str) -> Option<ExtractedSlot> {
    let lower = trimmed.to_ascii_lowercase();
    let explicit_cue = has_update_cue(&lower);

    // Pattern A: "set|update|override <subject>.<predicate> to <value>"
    //         or "set|update|override <key> to <value>"
    for prefix in ["override ", "update ", "set "] {
        if let Some(rest) = lower.strip_prefix(prefix)
            && let Some(idx) = rest.find(" to ")
        {
            let offset = prefix.len();
            let raw_lhs = trimmed[offset..offset + idx].trim();
            let raw_rhs = clean_value(&trimmed[offset + idx + 4..]);
            if !raw_lhs.is_empty() && !raw_rhs.is_empty() {
                let key = split_lhs_to_key(raw_lhs, "config");
                return Some(ExtractedSlot {
                    key,
                    value: raw_rhs,
                    is_explicit_update: true,
                    valid_from: None,
                    valid_until: None,
                    supersedes: None,
                    source_method: "nl_imperative_update",
                });
            }
        }
    }

    // Pattern B: "policy <name> is now|is|: <value>"
    if let Some(rest) = lower.strip_prefix("policy ") {
        let offset = "policy ".len();
        for sep in [" is now ", " changed to ", " updated to ", " is ", ": "] {
            if let Some(idx) = rest.find(sep) {
                let raw_name = trimmed[offset..offset + idx].trim();
                let raw_val = clean_value(&trimmed[offset + idx + sep.len()..]);
                if !raw_name.is_empty() && !raw_val.is_empty() {
                    return Some(ExtractedSlot {
                        key: SlotKey::new("policy", raw_name),
                        value: raw_val,
                        is_explicit_update: sep != " is " && sep != ": ",
                        valid_from: None,
                        valid_until: None,
                        supersedes: None,
                        source_method: "nl_policy",
                    });
                }
            }
        }
    }

    // Pattern C: "preference <name> is now|is|: <value>"
    if let Some(rest) = lower.strip_prefix("preference ") {
        let offset = "preference ".len();
        for sep in [" is now ", " changed to ", " updated to ", " is ", ": "] {
            if let Some(idx) = rest.find(sep) {
                let raw_name = trimmed[offset..offset + idx].trim();
                let raw_val = clean_value(&trimmed[offset + idx + sep.len()..]);
                if !raw_name.is_empty() && !raw_val.is_empty() {
                    return Some(ExtractedSlot {
                        key: SlotKey::new("preference", raw_name),
                        value: raw_val,
                        is_explicit_update: sep != " is " && sep != ": ",
                        valid_from: None,
                        valid_until: None,
                        supersedes: None,
                        source_method: "nl_preference",
                    });
                }
            }
        }
    }

    // Pattern D: "<subject>'s <predicate> (is now|changed to|updated to|is) <value>"
    if let Some(pos) = lower.find("'s ") {
        let subj = trimmed[..pos].trim();
        let after_pos = pos + 3;
        let rest_low = &lower[after_pos..];
        for sep in [
            " is now ",
            " changed to ",
            " updated to ",
            " switched to ",
            " set to ",
            " is ",
        ] {
            if let Some(sep_idx) = rest_low.find(sep) {
                let pred = trimmed[after_pos..after_pos + sep_idx].trim();
                let val = clean_value(&trimmed[after_pos + sep_idx + sep.len()..]);
                if !subj.is_empty() && !pred.is_empty() && !val.is_empty() {
                    return Some(ExtractedSlot {
                        key: SlotKey::new(subj, pred),
                        value: val,
                        is_explicit_update: sep != " is ",
                        valid_from: None,
                        valid_until: None,
                        supersedes: None,
                        source_method: "nl_possessive",
                    });
                }
            }
        }
    }

    // Pattern E: "<subject> moved to <value>" / "<subject> switched to <value>" / "<subject> prefers <value>"
    for (verb, pred, is_upd) in [
        (" moved to ", "location", true),
        (" switched to ", "choice", true),
        (" prefers ", "preference", explicit_cue),
    ] {
        if let Some(idx) = lower.find(verb) {
            let subj = trimmed[..idx].trim();
            let val = clean_value(&trimmed[idx + verb.len()..]);
            if !subj.is_empty() && !val.is_empty() && subj.split_whitespace().count() <= 4 {
                return Some(ExtractedSlot {
                    key: SlotKey::new(subj, pred),
                    value: val,
                    is_explicit_update: is_upd,
                    valid_from: None,
                    valid_until: None,
                    supersedes: None,
                    source_method: "nl_verb_slot",
                });
            }
        }
    }

    // Pattern F: "<subject> <predicate> is now|updated to|changed to|set to|is <value>"
    for sep in [
        " updated to ",
        " changed to ",
        " is now ",
        " set to ",
        " is ",
    ] {
        if let Some(idx) = lower.find(sep) {
            let lhs = trimmed[..idx].trim();
            let val = clean_value(&trimmed[idx + sep.len()..]);
            let words: Vec<&str> = lhs.split_whitespace().collect();
            if words.len() == 2 && !val.is_empty() {
                return Some(ExtractedSlot {
                    key: SlotKey::new(words[0], words[1]),
                    value: val,
                    is_explicit_update: sep != " is ",
                    valid_from: None,
                    valid_until: None,
                    supersedes: None,
                    source_method: "nl_binary_slot",
                });
            }
        }
    }

    None
}

fn split_lhs_to_key(raw_lhs: &str, default_subject: &str) -> SlotKey {
    if let Some((s, p)) = raw_lhs.split_once('.') {
        SlotKey::new(s, p)
    } else if let Some((s, p)) = raw_lhs.split_once(' ') {
        SlotKey::new(s, p)
    } else {
        SlotKey::new(default_subject, raw_lhs)
    }
}

/// Streaming bitemporal entity-slot ledger that automatically links `supersedes` edges
/// within authorized epistemic domains and delegates final resolution to
/// [`crate::answer_contract::process`].
#[derive(Debug, Default, Clone)]
pub struct SlotLedger {
    records: Vec<SlotRecord>,
    by_id: HashMap<String, usize>,
    /// Latest non-superseded record index per `(SlotKey, Domain_tag)`.
    latest_by_slot: BTreeMap<(SlotKey, u8), usize>,
}

fn domain_tag(d: Domain) -> u8 {
    match d {
        Domain::World => 0,
        Domain::System => 1,
        Domain::Reported => 2,
        Domain::Simulated => 3,
    }
}

impl SlotLedger {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.records.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    #[must_use]
    pub fn records(&self) -> &[SlotRecord] {
        &self.records
    }

    /// Ingest a structured entity-attribute slot assertion.
    #[allow(clippy::too_many_arguments)]
    pub fn ingest_structured(
        &mut self,
        record_id: impl Into<String>,
        subject: &str,
        predicate: &str,
        value: impl Into<String>,
        source_id: impl Into<String>,
        domain: Domain,
        valid_from: impl Into<String>,
        valid_until: Option<String>,
        recorded_at: impl Into<String>,
        explicit_supersedes: Option<String>,
        is_explicit_update: bool,
    ) -> IngestOutcome {
        let record_id = record_id.into();
        let value = value.into();
        let source_id = source_id.into();
        let valid_from = valid_from.into();
        let recorded_at = recorded_at.into();
        let key = SlotKey::new(subject, predicate);
        let dtag = domain_tag(domain);

        // Check if an explicit supersedes tries to cross epistemic domain boundaries.
        let mut blocked_cross_domain = false;
        let mut final_supersedes: Option<String> = None;
        let mut conflict_candidate = false;

        if let Some(target_id) = explicit_supersedes {
            if let Some(&idx) = self.by_id.get(&target_id) {
                if can_supersede_domain(domain, self.records[idx].domain) {
                    final_supersedes = Some(target_id);
                } else {
                    blocked_cross_domain = true;
                }
            } else {
                // Unknown target ID: preserve link so answer_contract can validate it.
                final_supersedes = Some(target_id);
            }
        } else {
            // Check whether another domain already holds this slot (for cross-domain audit).
            let any_other_domain = self
                .records
                .iter()
                .any(|r| r.key == key && !can_supersede_domain(domain, r.domain));

            if let Some(&prior_idx) = self.latest_by_slot.get(&(key.clone(), dtag)) {
                let prior = &self.records[prior_idx];
                if prior.value != value {
                    let new_rec_t = parse_instant(&recorded_at).ok();
                    let old_rec_t = parse_instant(&prior.recorded_at).ok();
                    let strictly_newer = match (new_rec_t, old_rec_t) {
                        (Some(n), Some(o)) => n > o,
                        _ => recorded_at > prior.recorded_at,
                    };
                    if strictly_newer || is_explicit_update {
                        final_supersedes = Some(prior.record_id.clone());
                    } else {
                        conflict_candidate = true;
                    }
                }
            } else if any_other_domain {
                blocked_cross_domain = true;
            }
        }

        let idx = self.records.len();
        let slot_str = key.as_id();
        self.records.push(SlotRecord {
            record_id: record_id.clone(),
            key: key.clone(),
            value: value.clone(),
            source_id,
            domain,
            valid_from,
            valid_until,
            recorded_at,
            supersedes: final_supersedes.clone(),
            is_explicit_update,
        });
        self.by_id.insert(record_id.clone(), idx);
        if !conflict_candidate {
            self.latest_by_slot.insert((key, dtag), idx);
        }

        IngestOutcome::Recorded {
            record_id,
            slot: slot_str,
            value,
            supersedes: final_supersedes,
            blocked_cross_domain,
            conflict_candidate,
        }
    }

    /// Extract a slot from free-form text / KV / JSON and ingest it into the ledger.
    pub fn ingest_text(
        &mut self,
        record_id: impl Into<String>,
        content: &str,
        source_id: impl Into<String>,
        domain: Domain,
        valid_from: impl Into<String>,
        valid_until: Option<String>,
        recorded_at: impl Into<String>,
    ) -> IngestOutcome {
        let Some(ext) = extract_slot(content) else {
            return IngestOutcome::SkippedNoSlot;
        };
        let vf = ext.valid_from.unwrap_or_else(|| valid_from.into());
        let vu = ext.valid_until.or(valid_until);
        self.ingest_structured(
            record_id,
            &ext.key.subject,
            &ext.key.predicate,
            ext.value,
            source_id,
            domain,
            vf,
            vu,
            recorded_at,
            ext.supersedes,
            ext.is_explicit_update,
        )
    }

    /// Resolve a slot query using [`crate::answer_contract::process`] as sole authority.
    /// Strictly enforces the causal boundary `recorded_at <= known_at`.
    pub fn resolve_slot(
        &self,
        question_id: &str,
        query: &str,
        subject: &str,
        predicate: &str,
        domain: Domain,
        valid_at: Vec<String>,
        known_at: &str,
    ) -> Result<Decision, String> {
        let known_instant = parse_instant(known_at).map_err(|e| e.to_string())?;
        let key = SlotKey::new(subject, predicate);
        let assertions: Vec<serde_json::Value> = self
            .records
            .iter()
            .filter(|r| r.key == key && r.domain == domain)
            .filter(|r| {
                parse_instant(&r.recorded_at)
                    .map(|t| t <= known_instant)
                    .unwrap_or(false)
            })
            .map(|r| {
                serde_json::json!({
                    "record_id": r.record_id,
                    "subject": r.key.subject,
                    "predicate": r.key.predicate,
                    "value": r.value,
                    "source_id": r.source_id,
                    "valid_from": r.valid_from,
                    "valid_until": r.valid_until,
                    "recorded_at": r.recorded_at,
                    "supersedes": r.supersedes,
                })
            })
            .collect();

        let payload = serde_json::json!({
            "assertions": assertions,
            "question": {
                "question_id": question_id,
                "query": query,
                "subject": key.subject,
                "predicate": key.predicate,
                "valid_at": valid_at,
                "known_at": known_at,
            }
        });
        let raw = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        match resolve_contract("resolve", &raw)? {
            Output::Resolve(decision) => Ok(decision),
            Output::Verify(_) => Err("unexpected verify output".into()),
        }
    }

    /// Return all record IDs superseded strictly as of `known_at` (zero future leakage).
    #[must_use]
    pub fn superseded_ids_as_of(&self, known_at: &str) -> HashSet<String> {
        let Ok(known_instant) = parse_instant(known_at) else {
            return HashSet::new();
        };
        let mut superseded = HashSet::new();
        for r in &self.records {
            if let Some(ref target) = r.supersedes
                && parse_instant(&r.recorded_at)
                    .map(|t| t <= known_instant)
                    .unwrap_or(false)
            {
                superseded.insert(target.clone());
            }
        }
        superseded
    }

    /// Filter/re-rank retrieval hits against the causal slot ledger at `known_at`.
    /// Superseded records are suppressed so cosine/BM25 similarity can never override
    /// a `supersedes` edge.
    #[must_use]
    pub fn evaluate_slot_hits(
        &self,
        hits: Vec<Hit>,
        known_at: &str,
        limit: usize,
    ) -> SlotPolicyEvaluation {
        let superseded = self.superseded_ids_as_of(known_at);
        let mut active: Vec<Hit> = Vec::new();
        let mut suppressed_record_ids: Vec<u64> = Vec::new();
        let mut active_slot_record_ids: Vec<u64> = Vec::new();

        for hit in hits {
            let id_str = hit.id.to_string();
            if superseded.contains(&id_str) {
                suppressed_record_ids.push(hit.id);
            } else {
                active_slot_record_ids.push(hit.id);
                active.push(hit);
            }
        }

        let effective_limit = if limit == 0 { 10 } else { limit };
        active.truncate(effective_limit);
        for (idx, h) in active.iter_mut().enumerate() {
            h.rank = idx + 1;
        }

        SlotPolicyEvaluation {
            hits: active,
            suppressed_record_ids,
            active_slot_record_ids,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::answer_contract::DecisionStatus;

    #[test]
    fn extracts_json_kv_and_nl_slots() {
        let j = extract_slot(r#"{"subject":"api","predicate":"port","value":"8788"}"#).unwrap();
        assert_eq!(j.key.as_id(), "api.port");
        assert_eq!(j.value, "8788");

        let kv = extract_slot("updated slot:user.theme=solarized_dark").unwrap();
        assert_eq!(kv.key.as_id(), "user.theme");
        assert_eq!(kv.value, "solarized_dark");
        assert!(kv.is_explicit_update);

        let nl1 = extract_slot("Alice's city changed to Austin.").unwrap();
        assert_eq!(nl1.key.as_id(), "alice.city");
        assert_eq!(nl1.value, "Austin");
        assert!(nl1.is_explicit_update);

        let nl2 = extract_slot("Policy retention_days is now 90").unwrap();
        assert_eq!(nl2.key.as_id(), "policy.retention_days");
        assert_eq!(nl2.value, "90");

        // branch= / commit= belong to branch_supersession.rs, not slot_supersession.rs.
        assert!(extract_slot("branch=main commit=abc1234").is_none());
    }

    #[test]
    fn enforces_cross_domain_immutability() {
        let mut ledger = SlotLedger::new();
        ledger.ingest_structured(
            "r1",
            "db",
            "endpoint",
            "prod.internal",
            "ops",
            Domain::World,
            "2026-01-01",
            None,
            "2026-01-01T10:00:00Z",
            None,
            false,
        );
        let attempt = ledger.ingest_structured(
            "r2",
            "db",
            "endpoint",
            "evil.example",
            "untrusted_chat",
            Domain::Reported,
            "2026-01-02",
            None,
            "2026-01-02T10:00:00Z",
            Some("r1".into()),
            true,
        );
        match attempt {
            IngestOutcome::Recorded {
                supersedes,
                blocked_cross_domain,
                ..
            } => {
                assert!(supersedes.is_none());
                assert!(blocked_cross_domain);
            }
            _ => panic!("expected Recorded"),
        }

        let dec = ledger
            .resolve_slot(
                "q1",
                "endpoint?",
                "db",
                "endpoint",
                Domain::World,
                vec!["2026-01-05".into()],
                "2026-01-05T00:00:00Z",
            )
            .unwrap();
        assert_eq!(dec.status, DecisionStatus::Answer);
        assert_eq!(dec.facts[0].value, "prod.internal");
    }

    #[test]
    fn streaming_supersession_respects_causal_boundary() {
        let mut ledger = SlotLedger::new();
        ledger.ingest_text(
            "1",
            "user theme is light",
            "src_a",
            Domain::Reported,
            "2026-01-01",
            None,
            "2026-01-01T09:00:00Z",
        );
        ledger.ingest_text(
            "2",
            "user theme changed to dark",
            "src_a",
            Domain::Reported,
            "2026-01-10",
            None,
            "2026-01-10T09:00:00Z",
        );

        // Before update: must see "light" (zero future leakage).
        let before = ledger
            .resolve_slot(
                "q_before",
                "theme?",
                "user",
                "theme",
                Domain::Reported,
                vec!["2026-01-05".into()],
                "2026-01-05T00:00:00Z",
            )
            .unwrap();
        assert_eq!(before.status, DecisionStatus::Answer);
        assert_eq!(before.facts[0].value, "light");

        // After update: must see "dark".
        let after = ledger
            .resolve_slot(
                "q_after",
                "theme?",
                "user",
                "theme",
                Domain::Reported,
                vec!["2026-01-15".into()],
                "2026-01-15T00:00:00Z",
            )
            .unwrap();
        assert_eq!(after.status, DecisionStatus::Answer);
        assert_eq!(after.facts[0].value, "dark");

        // Suppressed hits check: stale hit 1 even with higher cosine score must be dropped at t=15.
        let hits = vec![
            Hit {
                id: 1,
                score: 0.99,
                rank: 1,
                content: "user theme is light".into(),
                source: "src_a".into(),
                superseded_by: None,
                superseded_by_record_id: None,
                superseded_by_relation_id: None,
            },
            Hit {
                id: 2,
                score: 0.72,
                rank: 2,
                content: "user theme changed to dark".into(),
                source: "src_a".into(),
                superseded_by: None,
                superseded_by_record_id: None,
                superseded_by_relation_id: None,
            },
        ];
        let eval = ledger.evaluate_slot_hits(hits, "2026-01-15T00:00:00Z", 5);
        assert_eq!(eval.hits.len(), 1);
        assert_eq!(eval.hits[0].id, 2);
        assert_eq!(eval.suppressed_record_ids, vec![1]);
    }
}

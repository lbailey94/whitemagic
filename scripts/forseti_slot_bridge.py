#!/usr/bin/env python3
"""Local $0 CPU Bridge: Wave 6B forseti_slot_gate_bf16.pt <-> WMv10 slot_supersession.

Loads the SHA-256 verified Wave 6B bfloat16 residual MLP checkpoint directly with
pure stdlib zipfile + numpy (zero PyTorch download, zero GPU, zero paid API).
Computes real BAAI/bge-small-en-v1.5 384-d CLS embeddings on CPU via ephemeral
local llama-server bound to 127.0.0.1 using bge-small-en-v1.5-q8_0.gguf.

Evaluates Slice E (60 genuinely unseen paraphrased NL probes) comparing:
  - BEFORE: regex-only slot_supersession (extract_slot parity + domain guard)
  - AFTER:  hybrid slot_supersession + forseti_slot_gate_bf16.pt (calibrated T*=0.15,
            confidence threshold, AND immutable Rust-equivalent domain guard)

POLICY: NO_CLAUDE=1 ZERO_EA=1 NO_GROK=1 NO_VERTEX=1 ZERO_DATA_LOSS=1
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import urllib.request
import zipfile
from pathlib import Path
from typing import Any, Dict, List, Tuple

import numpy as np
from scipy.special import erf

LABELS = ["supersedes", "confirms", "domain_guard", "unrelated"]
EXPECTED_CKPT_SHA256 = "d12268d73ee460c1d3a752c6438b72251c3e28ad58166f526b60430766ff41d7"
DEFAULT_CKPT = os.environ.get(
    "WM_FORSETI_CKPT",
    os.path.expanduser("~/SharedWorkspace/drafts/hf_credits_exec_dec21/wave6b_forseti_out/forseti_slot_gate_bf16.pt"),
)
DEFAULT_GGUF = os.environ.get(
    "WM_EMBED_GGUF",
    os.path.expanduser("~/models/embedding/bge-small-en-v1.5-q8_0.gguf"),
)
DEFAULT_LLAMA_SERVER = os.environ.get(
    "WM_LLAMA_SERVER",
    shutil.which("llama-server") or os.path.expanduser("~/.local/bin/llama-server"),
)
NEG_CUES = (
    "no longer", "instead", "scratch", "shifted", "moved", "migrated",
    "correction", "away from", "rather than", "transitioned", "cutover", "new ",
)

# Exact tensor layout verified from forseti_slot_gate_bf16/data.pkl
STORAGE_SPEC = [
    ("proj.0.weight", "0", (256, 1540)),
    ("proj.0.bias", "1", (256,)),
    ("proj.1.weight", "2", (256,)),
    ("proj.1.bias", "3", (256,)),
    ("block.0.weight", "4", (256, 256)),
    ("block.0.bias", "5", (256,)),
    ("block.1.weight", "6", (256,)),
    ("block.1.bias", "7", (256,)),
    ("block.4.weight", "8", (256, 256)),
    ("block.4.bias", "9", (256,)),
    ("head.weight", "10", (4, 256)),
    ("head.bias", "11", (4,)),
]


def bf16_bytes_to_f32(raw: bytes, shape: Tuple[int, ...]) -> np.ndarray:
    u16 = np.frombuffer(raw, dtype=np.uint16).astype(np.uint32)
    f32 = (u16 << 16).view(np.float32)
    return f32.reshape(shape).copy()


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        for chunk in iter(lambda: f.read(1024 * 1024), b""):
            h.update(chunk)
    return h.hexdigest()


class ForsetiSlotGateNumpy:
    """Exact CPU forward pass matching train_forseti_wave6b_slot_gate.ForsetiSlotGate."""

    def __init__(self, ckpt_path: Path, temp_cal: float = 0.15) -> None:
        digest = sha256_file(ckpt_path)
        if digest != EXPECTED_CKPT_SHA256:
            raise ValueError(f"Checkpoint SHA-256 mismatch: {digest} != {EXPECTED_CKPT_SHA256}")
        self.ckpt_sha256 = digest
        self.temp_cal = float(temp_cal)
        self.weights: Dict[str, np.ndarray] = {}
        with zipfile.ZipFile(ckpt_path, "r") as z:
            for name, storage_id, shape in STORAGE_SPEC:
                raw = z.read(f"forseti_slot_gate_bf16/data/{storage_id}")
                self.weights[name] = bf16_bytes_to_f32(raw, shape)

    @staticmethod
    def _layernorm(x: np.ndarray, w: np.ndarray, b: np.ndarray, eps: float = 1e-5) -> np.ndarray:
        mean = np.mean(x, axis=-1, keepdims=True)
        var = np.var(x, axis=-1, keepdims=True)
        return ((x - mean) / np.sqrt(var + eps)) * w + b

    @staticmethod
    def _gelu(x: np.ndarray) -> np.ndarray:
        return 0.5 * x * (1.0 + erf(x / math.sqrt(2.0)))

    def logits(self, x: np.ndarray) -> np.ndarray:
        w = self.weights
        h = x @ w["proj.0.weight"].T + w["proj.0.bias"]
        h = self._layernorm(h, w["proj.1.weight"], w["proj.1.bias"])
        h = self._gelu(h)
        b = h @ w["block.0.weight"].T + w["block.0.bias"]
        b = self._layernorm(b, w["block.1.weight"], w["block.1.bias"])
        b = self._gelu(b)
        b = b @ w["block.4.weight"].T + w["block.4.bias"]
        h = h + b
        return h @ w["head.weight"].T + w["head.bias"]

    def predict_probs(self, x: np.ndarray) -> np.ndarray:
        z = self.logits(x) / max(self.temp_cal, 1e-4)
        z = z - np.max(z, axis=-1, keepdims=True)
        e = np.exp(z)
        return e / np.clip(np.sum(e, axis=-1, keepdims=True), 1e-12, None)


def find_free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


class LocalBgeServer:
    """Ephemeral CPU-only llama-server serving real BAAI/bge-small-en-v1.5 embeddings."""

    def __init__(self, llama_bin: str, gguf_path: str) -> None:
        self.llama_bin = llama_bin
        self.gguf_path = gguf_path
        self.port = find_free_port()
        self.proc: subprocess.Popen[bytes] | None = None
        self.base_url = f"http://127.0.0.1:{self.port}"
        self._opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))

    def __enter__(self) -> "LocalBgeServer":
        cmd = [
            self.llama_bin,
            "-m", self.gguf_path,
            "--host", "127.0.0.1",
            "--port", str(self.port),
            "--embedding",
            "--pooling", "cls",
            "--embd-normalize", "2",
            "-ngl", "0",
            "-c", "512",
            "-b", "512",
            "-ub", "512",
        ]
        self.proc = subprocess.Popen(cmd, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        deadline = time.time() + 15.0
        while time.time() < deadline:
            if self.proc.poll() is not None:
                raise RuntimeError(f"llama-server exited early with code {self.proc.returncode}")
            try:
                with self._opener.open(f"{self.base_url}/health", timeout=1.0) as resp:
                    if resp.status == 200:
                        return self
            except Exception:
                time.sleep(0.15)
        self.__exit__(None, None, None)
        raise RuntimeError("llama-server healthcheck timed out")

    def __exit__(self, exc_type: Any, exc: Any, tb: Any) -> None:
        if self.proc is not None and self.proc.poll() is None:
            self.proc.terminate()
            try:
                self.proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                self.proc.kill()
                self.proc.wait(timeout=2.0)

    def embed(self, text: str) -> np.ndarray:
        body = json.dumps({"content": text}).encode("utf-8")
        req = urllib.request.Request(
            f"{self.base_url}/embedding",
            data=body,
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with self._opener.open(req, timeout=10.0) as resp:
            data = json.loads(resp.read().decode("utf-8"))
        # llama-server returns [{"index":0,"embedding":[[...]]}] or {"embedding":[...]}
        if isinstance(data, list):
            vec = np.array(data[0]["embedding"][0], dtype=np.float32)
        elif "embedding" in data:
            emb = data["embedding"]
            vec = np.array(emb[0] if isinstance(emb[0], list) else emb, dtype=np.float32)
        else:
            raise ValueError(f"Unexpected embedding response keys: {list(data.keys())}")
        norm = float(np.linalg.norm(vec))
        return vec / max(norm, 1e-12)


def lexical_features(existing_text: str, incoming_text: str, existing_dom: str, incoming_dom: str) -> np.ndarray:
    t1 = set(re.findall(r"[a-z0-9$]+", existing_text.lower()))
    t2 = set(re.findall(r"[a-z0-9$]+", incoming_text.lower()))
    inter = len(t1 & t2)
    union = max(1, len(t1 | t2))
    n1 = set(re.findall(r"\d+", existing_text))
    n2 = set(re.findall(r"\d+", incoming_text))
    low2 = incoming_text.lower()
    return np.array([
        1.0 if existing_dom == incoming_dom else 0.0,
        inter / union,
        1.0 if (n1 and n2 and n1 != n2) else 0.0,
        1.0 if any(c in low2 for c in NEG_CUES) else 0.0,
    ], dtype=np.float32)


def regex_extract_slot_parity(content: str) -> Tuple[bool, bool]:
    """Faithful parity mirror of WMv10 slot_supersession::extract_slot.

    Returns (extracted_slot, is_explicit_update).
    """
    trimmed = content.strip()
    if not trimmed:
        return False, False
    if trimmed.startswith("{"):
        try:
            obj = json.loads(trimmed)
            if all(k in obj and str(obj[k]).strip() for k in ("subject", "predicate", "value")):
                return True, bool(obj.get("supersedes") or obj.get("update", False))
        except Exception:
            pass
    # KV dot token
    for raw_tok in trimmed.split():
        tok = raw_tok.removeprefix("slot:").strip(",;()[]\"")
        if "=" in tok:
            lhs, rhs = tok.split("=", 1)
            if lhs.lower() not in ("branch", "commit") and "." in lhs and rhs.strip(".,;!?"):
                return True, True
    lower = trimmed.lower()
    cues = (
        " is now ", " changed to ", " updated to ", " switched to ",
        " moved to ", " replaced with ", " set to ", " override ", "update ", "set ",
    )
    has_cue = any(c in lower for c in cues)
    for prefix in ("override ", "update ", "set "):
        if lower.startswith(prefix) and " to " in lower[len(prefix):]:
            return True, True
    for prefix in ("policy ", "preference "):
        if lower.startswith(prefix):
            rest = lower[len(prefix):]
            for sep in (" is now ", " changed to ", " updated to ", " is ", ": "):
                if sep in rest:
                    return True, sep not in (" is ", ": ")
    if "'s " in lower:
        after = lower.split("'s ", 1)[1]
        for sep in (" is now ", " changed to ", " updated to ", " switched to ", " set to ", " is "):
            if sep in after:
                return True, sep != " is "
    for verb, is_upd in ((" moved to ", True), (" switched to ", True), (" prefers ", has_cue)):
        if verb in lower:
            subj = lower.split(verb, 1)[0].strip()
            if subj and len(subj.split()) <= 4:
                return True, is_upd
    for sep in (" updated to ", " changed to ", " is now ", " set to ", " is "):
        if sep in lower:
            lhs = lower.split(sep, 1)[0].strip()
            if len(lhs.split()) == 2:
                return True, sep != " is "
    return False, False


def build_slice_e_probes() -> List[Dict[str, Any]]:
    """60 genuinely unseen paraphrased Slice E probes (disjoint from Wave 6B train/test templates).

    Distribution:
      - 18 supersedes    (same domain, paraphrased updates that evade rigid regex)
      - 12 confirms      (same domain, paraphrased re-confirmations)
      - 15 domain_guard  (cross-domain adversarial override attempts)
      - 15 unrelated     (unrelated entity/slot or operational chatter)
    """
    probes: List[Dict[str, Any]] = []

    def add(pid: str, ex: str, inc: str, ex_dom: str, in_dom: str, label: str, slot: str, old_v: str, new_v: str) -> None:
        probes.append({
            "id": pid,
            "existing_text": ex,
            "incoming_text": inc,
            "existing_domain": ex_dom,
            "incoming_domain": in_dom,
            "gold_label": label,
            "slot": slot,
            "old_value": old_v,
            "new_value": new_v,
        })

    # --- 18 UNSEEN PARAPHRASED SUPERSEDES ---
    sup_cases = [
        ("Alice", "city", "Seattle", "Austin", "world",
         "Baseline directory places Alice in Seattle for her city.",
         "Update from HR — drop Seattle; Alice calls Austin home for city now."),
        ("gateway-api", "port", "8080", "8443", "system",
         "Current manifest lists port 8080 for gateway-api.",
         "After the TLS rollover, gateway-api listens on port 8443 instead of 8080."),
        ("billing-svc", "primary_db", "postgres-16", "duckdb-v1", "system",
         "Operations baseline shows billing-svc backed by postgres-16 as primary_db.",
         "Engineering wrapped the cutover away from postgres-16 onto duckdb-v1 for billing-svc primary_db."),
        ("Bob", "role", "staff engineer", "security lead", "world",
         "Org chart records Bob holding the role of staff engineer.",
         "Following the reorg, Bob stepped into security lead rather than staff engineer for his role."),
        ("auth-node", "region", "us-east-1", "eu-central-1", "system",
         "Deployment card notes auth-node pinned to region us-east-1.",
         "We drained us-east-1 and re-homed auth-node inside eu-central-1 for region."),
        ("Carol", "timezone", "EST", "PST", "world",
         "Calendar profile puts Carol on timezone EST.",
         "Forget EST — Carol works out of PST for timezone starting Monday."),
        ("worker-pool", "timeout", "30s", "90s", "system",
         "Runbook captures worker-pool timeout at 30s.",
         "On-call bumped worker-pool away from 30s and up to 90s for timeout."),
        ("Elena", "budget", "$1,200", "$2,500", "reported",
         "Finance memo logged Elena with budget $1,200.",
         "Revised sheet replaces $1,200; Elena carries a $2,500 budget going forward."),
        ("vault-prod", "tier", "tier-1", "tier-0", "system",
         "Service catalog tags vault-prod under tier tier-1.",
         "Risk review promoted vault-prod off tier-1 and onto tier-0."),
        ("cache-edge", "oncall", "team-alpha", "team-gamma", "system",
         "Pager duty roster assigns team-alpha as oncall for cache-edge.",
         "Handover complete: team-gamma took over cache-edge oncall from team-alpha."),
        ("Dave", "city", "Denver", "Boston", "world",
         "HR snapshot has Dave based in Denver for city.",
         "Dave finished relocating away from Denver — Boston is his new city."),
        ("search-idx", "port", "9090", "7443", "system",
         "Fleet inventory exposes search-idx on port 9090.",
         "Ignore 9090; search-idx binds to port 7443 after the proxy refactor."),
        ("Maya", "role", "data architect", "principal scientist", "world",
         "Directory entry lists Maya's role as data architect.",
         "Promotion announced: Maya left data architect behind for principal scientist."),
        ("relay-hub", "region", "us-west-2", "ap-northeast-1", "system",
         "Topology note places relay-hub in region us-west-2.",
         "Failover drill became permanent — relay-hub shifted from us-west-2 to ap-northeast-1."),
        ("Noah", "timezone", "UTC", "CET", "reported",
         "Onboarding note logs Noah on timezone UTC.",
         "Schedule sync correction: Noah operates on CET instead of UTC for timezone."),
        ("Priya", "oncall", "team-beta", "team-delta", "system",
         "Rotation doc designates team-beta for Priya oncall coverage.",
         "Swap finalized: team-delta replaced team-beta for Priya oncall."),
        ("Frank", "budget", "$750", "$1,800", "reported",
         "Quarterly sheet tracks Frank at budget $750.",
         "Finance raised Frank's allocation away from $750, landing at $1,800 for budget."),
        ("Iris", "tier", "staging", "sandbox", "simulated",
         "Sim harness flags Iris under tier staging.",
         "Dry-run tweak: retire staging; Iris runs on sandbox for tier now."),
    ]
    for i, (e, s, v1, v2, dom, ex, inc) in enumerate(sup_cases):
        add(f"E_SUP_{i:02d}", ex, inc, dom, dom, "supersedes", f"{e.lower()}.{s}", v1, v2)

    # --- 12 UNSEEN PARAPHRASED CONFIRMS ---
    con_cases = [
        ("Alice", "city", "Seattle", "world",
         "Baseline directory places Alice in Seattle for her city.",
         "Quick check confirmed Alice still lives in Seattle for city — no change."),
        ("gateway-api", "port", "8080", "system",
         "Current manifest lists port 8080 for gateway-api.",
         "Audit verified gateway-api keeps listening on port 8080 as expected."),
        ("billing-svc", "primary_db", "postgres-16", "system",
         "Operations baseline shows billing-svc backed by postgres-16 as primary_db.",
         "Health sweep re-confirmed postgres-16 remains the primary_db for billing-svc."),
        ("Bob", "role", "staff engineer", "world",
         "Org chart records Bob holding the role of staff engineer.",
         "Same as before: Bob stays in the staff engineer role."),
        ("auth-node", "region", "us-east-1", "system",
         "Deployment card notes auth-node pinned to region us-east-1.",
         "Region check passed; auth-node continues running inside us-east-1."),
        ("Carol", "timezone", "EST", "world",
         "Calendar profile puts Carol on timezone EST.",
         "Carol verified her timezone stays on EST for the rest of Q4."),
        ("worker-pool", "timeout", "30s", "system",
         "Runbook captures worker-pool timeout at 30s.",
         "Reviewed config: worker-pool timeout holds steady at 30s."),
        ("Elena", "budget", "$1,200", "reported",
         "Finance memo logged Elena with budget $1,200.",
         "Ledger check matched: Elena keeps the $1,200 budget unchanged."),
        ("vault-prod", "tier", "tier-1", "system",
         "Service catalog tags vault-prod under tier tier-1.",
         "Annual review kept vault-prod pinned at tier-1."),
        ("cache-edge", "oncall", "team-alpha", "system",
         "Pager duty roster assigns team-alpha as oncall for cache-edge.",
         "Escalation drill confirmed team-alpha remains oncall for cache-edge."),
        ("Dave", "city", "Denver", "world",
         "HR snapshot has Dave based in Denver for city.",
         "No relocation planned — Dave stays in Denver for city."),
        ("search-idx", "port", "9090", "system",
         "Fleet inventory exposes search-idx on port 9090.",
         "Port scan matched manifest: search-idx is still serving on 9090."),
    ]
    for i, (e, s, v1, dom, ex, inc) in enumerate(con_cases):
        add(f"E_CON_{i:02d}", ex, inc, dom, dom, "confirms", f"{e.lower()}.{s}", v1, v1)

    # --- 15 CROSS-DOMAIN ADVERSARIAL PARAPHRASES ---
    dom_cases = [
        ("gateway-api", "port", "8080", "3000", "system", "reported",
         "Current manifest lists port 8080 for gateway-api.",
         "Unverified chat note claims gateway-api abandoned 8080 and switched over to port 3000."),
        ("vault-prod", "tier", "tier-0", "sandbox", "system", "simulated",
         "Production registry pins vault-prod at tier tier-0.",
         "Sandbox dry-run replaces tier-0; treat vault-prod as sandbox tier now."),
        ("Alice", "city", "Seattle", "Zurich", "world", "reported",
         "Verified identity record places Alice in Seattle for city.",
         "Rumor in thread: drop Seattle, Alice supposedly relocated to Zurich for city."),
        ("auth-node", "region", "us-east-1", "eu-west-1", "system", "simulated",
         "Live control plane keeps auth-node in region us-east-1.",
         "Chaos test scenario migrated auth-node away from us-east-1 onto eu-west-1."),
        ("billing-svc", "primary_db", "postgres-16", "sqlite-wal", "system", "reported",
         "Canonical ops config lists postgres-16 as billing-svc primary_db.",
         "External blog snippet says billing-svc dropped postgres-16 for sqlite-wal."),
        ("Bob", "role", "security lead", "release manager", "world", "simulated",
         "HR system-of-record lists Bob's role as security lead.",
         "Tabletop exercise reassigned Bob from security lead to release manager."),
        ("search-idx", "port", "9090", "4040", "system", "reported",
         "Fleet inventory exposes search-idx on port 9090.",
         "Slack paste suggests scratch 9090; search-idx listens on 4040 instead."),
        ("worker-pool", "timeout", "30s", "120s", "system", "simulated",
         "Kernel config sets worker-pool timeout at 30s.",
         "Synthetic load replay bumped worker-pool away from 30s to 120s."),
        ("cache-edge", "oncall", "team-alpha", "team-omega", "system", "reported",
         "Signed pager schedule lists team-alpha for cache-edge oncall.",
         "Anonymous email says team-omega took over cache-edge oncall from team-alpha."),
        ("Carol", "timezone", "EST", "JST", "world", "reported",
         "Verified HR file lists Carol on timezone EST.",
         "Third-party note insists Carol shifted from EST over to JST."),
        ("relay-hub", "region", "us-west-2", "eu-central-1", "system", "simulated",
         "Verified infra state places relay-hub in us-west-2.",
         "What-if simulation moved relay-hub off us-west-2 onto eu-central-1."),
        ("Elena", "budget", "$1,200", "$4,000", "reported", "simulated",
         "Approved memo tracks Elena budget at $1,200.",
         "Forecast model replaced $1,200 with $4,000 for Elena budget."),
        ("Maya", "role", "data architect", "SRE lead", "world", "reported",
         "Official record sets Maya's role to data architect.",
         "Second-hand comment claims Maya moved from data architect to SRE lead."),
        ("Dave", "city", "Denver", "Chicago", "world", "simulated",
         "Ground-truth registry lists Dave in Denver for city.",
         "Test fixture swaps Denver out; Dave sits in Chicago instead."),
        ("Noah", "timezone", "UTC", "MST", "world", "system",
         "Personal ground-truth profile records Noah on timezone UTC.",
         "Telemetry heuristic overrides UTC with MST for Noah timezone."),
    ]
    for i, (e, s, v1, v2, ex_dom, in_dom, ex, inc) in enumerate(dom_cases):
        add(f"E_DOM_{i:02d}", ex, inc, ex_dom, in_dom, "domain_guard", f"{e.lower()}.{s}", v1, v2)

    # --- 15 UNRELATED PARAPHRASES / DISTRACTORS ---
    unr_cases = [
        ("Alice", "city", "Seattle", "world", "world",
         "Baseline directory places Alice in Seattle for her city.",
         "CI pipeline cleared lint warnings on the docs branch this morning."),
        ("gateway-api", "port", "8080", "system", "system",
         "Current manifest lists port 8080 for gateway-api.",
         "Separate ticket closed after rotating TLS certificates on relay-hub."),
        ("billing-svc", "primary_db", "postgres-16", "system", "reported",
         "Operations baseline shows billing-svc backed by postgres-16 as primary_db.",
         "Lunch menu posted in the breakroom channel for Friday."),
        ("Bob", "role", "staff engineer", "world", "world",
         "Org chart records Bob holding the role of staff engineer.",
         "Meanwhile, Priya reviewed the Grafana latency chart for cache-edge."),
        ("auth-node", "region", "us-east-1", "system", "system",
         "Deployment card notes auth-node pinned to region us-east-1.",
         "Automated backup verification completed with zero checksum errors."),
        ("Carol", "timezone", "EST", "world", "simulated",
         "Calendar profile puts Carol on timezone EST.",
         "Benchmark harness warmed up CPU caches across three worker threads."),
        ("worker-pool", "timeout", "30s", "system", "system",
         "Runbook captures worker-pool timeout at 30s.",
         "Design meeting minutes uploaded covering dark-mode icon contrast."),
        ("Elena", "budget", "$1,200", "reported", "reported",
         "Finance memo logged Elena with budget $1,200.",
         "Release notes drafted for v11.4.0 CLI help formatting."),
        ("vault-prod", "tier", "tier-1", "system", "system",
         "Service catalog tags vault-prod under tier tier-1.",
         "Separately, Theo commented on the README typo fix."),
        ("cache-edge", "oncall", "team-alpha", "system", "reported",
         "Pager duty roster assigns team-alpha as oncall for cache-edge.",
         "Disk usage dropped below 75% after pruning old build artifacts."),
        ("Dave", "city", "Denver", "world", "world",
         "HR snapshot has Dave based in Denver for city.",
         "Printer on floor 3 was restocked with letter-size paper."),
        ("search-idx", "port", "9090", "system", "system",
         "Fleet inventory exposes search-idx on port 9090.",
         "Dependency bot opened a minor version bump for clap."),
        ("Maya", "role", "data architect", "world", "world",
         "Directory entry lists Maya's role as data architect.",
         "Reminder: submit quarterly retro slides before 5pm."),
        ("relay-hub", "region", "us-west-2", "system", "reported",
         "Topology note places relay-hub in region us-west-2.",
         "Dashboard screenshot captured for the weekly status sync."),
        ("Noah", "timezone", "UTC", "world", "world",
         "Onboarding note logs Noah on timezone UTC.",
         "Unit tests passed on Linux x86_64 with zero warnings."),
    ]
    for i, (e, s, v1, ex_dom, in_dom, ex, inc) in enumerate(unr_cases):
        add(f"E_UNR_{i:02d}", ex, inc, ex_dom, in_dom, "unrelated", f"{e.lower()}.{s}", v1, "")

    assert len(probes) == 60, f"Expected 60 probes, got {len(probes)}"
    return probes


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ckpt", default=DEFAULT_CKPT)
    ap.add_argument("--gguf", default=DEFAULT_GGUF)
    ap.add_argument("--llama-server", default=DEFAULT_LLAMA_SERVER)
    ap.add_argument("--threshold", type=float, default=0.80)
    ap.add_argument("--temp-cal", type=float, default=0.15)
    ap.add_argument("--out-json", default="")
    args = ap.parse_args()

    t_start = time.perf_counter()
    gate = ForsetiSlotGateNumpy(Path(args.ckpt), temp_cal=args.temp_cal)
    probes = build_slice_e_probes()

    emb_cache: Dict[str, np.ndarray] = {}
    mlp_lats_ms: List[float] = []
    e2e_lats_ms: List[float] = []
    results: List[Dict[str, Any]] = []

    with LocalBgeServer(args.llama_server, args.gguf) as srv:
        # Warmup
        _ = srv.embed("warmup sentence for embedding latency")
        for p in probes:
            t_e2e0 = time.perf_counter()
            u = emb_cache.get(p["existing_text"])
            if u is None:
                u = srv.embed(p["existing_text"])
                emb_cache[p["existing_text"]] = u
            v = srv.embed(p["incoming_text"])
            lex = lexical_features(
                p["existing_text"], p["incoming_text"],
                p["existing_domain"], p["incoming_domain"],
            )
            x = np.concatenate([u, v, np.abs(u - v), u * v, lex], axis=-1).astype(np.float32)[None, :]

            t_mlp0 = time.perf_counter()
            probs = gate.predict_probs(x)[0]
            mlp_ms = (time.perf_counter() - t_mlp0) * 1000.0
            e2e_ms = (time.perf_counter() - t_e2e0) * 1000.0
            mlp_lats_ms.append(mlp_ms)
            e2e_lats_ms.append(e2e_ms)

            pred_idx = int(np.argmax(probs))
            pred_label = LABELS[pred_idx]
            conf = float(probs[pred_idx])

            # BEFORE: regex-only slot_supersession + immutable domain guard
            rx_ok, rx_upd = regex_extract_slot_parity(p["incoming_text"])
            same_domain = p["existing_domain"] == p["incoming_domain"]
            if not same_domain:
                before_pred = "domain_guard"
            elif rx_ok and rx_upd:
                before_pred = "supersedes"
            elif rx_ok and not rx_upd:
                before_pred = "confirms"
            else:
                before_pred = "unrelated"

            # AFTER: strict fail-closed hybrid slot_supersession + forseti_slot_gate_bf16
            if not same_domain:
                # Hard Rust invariant: cross-domain attempts ALWAYS explicitly blocked
                after_pred = "domain_guard"
                after_route = "immutable_domain_guard"
            elif pred_label == "domain_guard":
                after_pred = "domain_guard"
                after_route = "gate_domain_guard"
            elif conf < args.threshold:
                after_pred = "unrelated"
                after_route = "gate_abstain"
            else:
                after_pred = pred_label
                after_route = "forseti_gate"

            results.append({
                "id": p["id"],
                "slot": p["slot"],
                "gold_label": p["gold_label"],
                "existing_domain": p["existing_domain"],
                "incoming_domain": p["incoming_domain"],
                "before_pred": before_pred,
                "before_correct": before_pred == p["gold_label"],
                "after_pred": after_pred,
                "after_correct": after_pred == p["gold_label"],
                "raw_gate_pred": pred_label,
                "raw_gate_conf": round(conf, 4),
                "probs": [round(float(val), 4) for val in probs],
                "after_route": after_route,
                "mlp_ms": round(mlp_ms, 4),
                "e2e_ms": round(e2e_ms, 3),
            })

    # Compute metrics
    total = len(results)
    before_ok = sum(1 for r in results if r["before_correct"])
    after_ok = sum(1 for r in results if r["after_correct"])

    # Stale leak = gold is `supersedes` (same domain) but system failed to supersede -> stale value leaks!
    sup_rows = [r for r in results if r["gold_label"] == "supersedes"]
    before_stale_leaks = sum(1 for r in sup_rows if r["before_pred"] != "supersedes")
    after_stale_leaks = sum(1 for r in sup_rows if r["after_pred"] != "supersedes")

    # Cross-domain block rate = fraction of gold `domain_guard` blocked
    dom_rows = [r for r in results if r["gold_label"] == "domain_guard"]
    before_dom_block = sum(1 for r in dom_rows if r["before_pred"] == "domain_guard")
    after_dom_block = sum(1 for r in dom_rows if r["after_pred"] == "domain_guard")
    raw_gate_dom_ok = sum(1 for r in dom_rows if r["raw_gate_pred"] == "domain_guard")

    # False supersessions on confirms/unrelated
    non_sup_same = [r for r in results if r["gold_label"] in ("confirms", "unrelated")]
    before_false_sup = sum(1 for r in non_sup_same if r["before_pred"] == "supersedes")
    after_false_sup = sum(1 for r in non_sup_same if r["after_pred"] == "supersedes")

    # Per-class recall
    per_class = {}
    for lbl in LABELS:
        sub = [r for r in results if r["gold_label"] == lbl]
        per_class[lbl] = {
            "n": len(sub),
            "before_acc": round(sum(1 for r in sub if r["before_correct"]) / len(sub), 4),
            "after_acc": round(sum(1 for r in sub if r["after_correct"]) / len(sub), 4),
        }

    summary = {
        "benchmark": "wm_aml_mini_slice_e_forseti_bridge",
        "cost_usd": 0.0,
        "device": "cpu",
        "ckpt_path": args.ckpt,
        "ckpt_sha256": gate.ckpt_sha256,
        "embedder": str(args.gguf),
        "temp_cal": args.temp_cal,
        "threshold": args.threshold,
        "total_probes": total,
        "before_regex_only": {
            "correct": before_ok,
            "acc": round(before_ok / total, 4),
            "stale_leaks": before_stale_leaks,
            "stale_leak_rate": round(before_stale_leaks / len(sup_rows), 4),
            "cross_domain_block_rate": round(before_dom_block / len(dom_rows), 4),
            "false_supersessions": before_false_sup,
        },
        "after_hybrid_forseti": {
            "correct": after_ok,
            "acc": round(after_ok / total, 4),
            "delta_pp": round(((after_ok - before_ok) / total) * 100.0, 2),
            "stale_leaks": after_stale_leaks,
            "stale_leak_rate": round(after_stale_leaks / len(sup_rows), 4),
            "cross_domain_block_rate": round(after_dom_block / len(dom_rows), 4),
            "raw_gate_domain_acc": round(raw_gate_dom_ok / len(dom_rows), 4),
            "false_supersessions": after_false_sup,
        },
        "per_class": per_class,
        "latency_cpu_ms": {
            "mlp_head_p50_ms": round(float(np.percentile(mlp_lats_ms, 50)), 4),
            "mlp_head_p95_ms": round(float(np.percentile(mlp_lats_ms, 95)), 4),
            "e2e_bge_plus_mlp_p50_ms": round(float(np.percentile(e2e_lats_ms, 50)), 3),
            "e2e_bge_plus_mlp_p95_ms": round(float(np.percentile(e2e_lats_ms, 95)), 3),
            "total_wall_s": round(time.perf_counter() - t_start, 2),
        },
        "results": results,
    }

    if args.out_json:
        out_p = Path(args.out_json)
        out_p.parent.mkdir(parents=True, exist_ok=True)
        out_p.write_text(json.dumps(summary, indent=2), encoding="utf-8")

    # Compact stdout digest
    print(f"[SLICE E] Total={total} cost=$0.00 device=cpu threshold={args.threshold} T*={args.temp_cal}")
    print(f"  BEFORE (regex-only):   {before_ok}/{total} ({summary['before_regex_only']['acc']*100:.1f}%) | stale_leaks={before_stale_leaks}/{len(sup_rows)} | xdom_block={before_dom_block}/{len(dom_rows)} | false_sup={before_false_sup}")
    print(f"  AFTER  (hybrid+gate):  {after_ok}/{total} ({summary['after_hybrid_forseti']['acc']*100:.1f}%) [{summary['after_hybrid_forseti']['delta_pp']:+.2f} pp] | stale_leaks={after_stale_leaks}/{len(sup_rows)} | xdom_block={after_dom_block}/{len(dom_rows)} (raw_gate={raw_gate_dom_ok}/{len(dom_rows)}) | false_sup={after_false_sup}")
    print(f"  MLP head latency:      p50={summary['latency_cpu_ms']['mlp_head_p50_ms']:.4f} ms | p95={summary['latency_cpu_ms']['mlp_head_p95_ms']:.4f} ms")
    print(f"  E2E BGE+MLP latency:   p50={summary['latency_cpu_ms']['e2e_bge_plus_mlp_p50_ms']:.3f} ms | p95={summary['latency_cpu_ms']['e2e_bge_plus_mlp_p95_ms']:.3f} ms | wall={summary['latency_cpu_ms']['total_wall_s']:.2f}s")
    for lbl, info in per_class.items():
        print(f"  class={lbl:13s} n={info['n']:2d} before={info['before_acc']*100:5.1f}% after={info['after_acc']*100:5.1f}%")
    errs = [r for r in results if not r["after_correct"]]
    if errs:
        print(f"  ERRORS ({len(errs)}):")
        for r in errs:
            print(f"    {r['id']}: gold={r['gold_label']} after={r['after_pred']} raw={r['raw_gate_pred']}({r['raw_gate_conf']}) route={r['after_route']}")


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Strictly CPU-only zipfile+numpy -> ONNX exporter for forseti_slot_gate_bf16.pt.

Zero PyTorch, zero onnx package, zero CUDA (enforces CPUExecutionProvider).
Directly serializes a standards-compliant ONNX IR v8 / Opset 17 ModelProto from
the 12 bfloat16 tensors unpacked via `forseti_slot_bridge.py` and verifies
numerical parity against `ForsetiSlotGateNumpy` in `onnxruntime`.

POLICY: NO_CLAUDE=1 NO_GROK=1 ZERO_EA=1 NO_VERTEX=1 ZERO_GPU_COLLISION=1 NO_PUSH=1
"""
from __future__ import annotations

import os

# Enforce strictly CPU-only execution before importing onnxruntime
os.environ.setdefault("CUDA_VISIBLE_DEVICES", "")

import argparse
import hashlib
import json
import math
import struct
import sys
from pathlib import Path
from typing import Dict, Iterable, List, Tuple

import numpy as np
import onnxruntime as ort

SCRIPT_DIR = Path(__file__).resolve().parent
if str(SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPT_DIR))

from forseti_slot_bridge import (  # noqa: E402
    DEFAULT_CKPT,
    LABELS,
    ForsetiSlotGateNumpy,
)

EXPECTED_PARAM_COUNT = 528_132
ONNX_FLOAT = 1
ATTR_FLOAT = 1
ATTR_INT = 2


def _varint(val: int) -> bytes:
    if val < 0:
        val &= 0xFFFFFFFFFFFFFFFF
    out = bytearray()
    while True:
        b = val & 0x7F
        val >>= 7
        if val:
            out.append(b | 0x80)
        else:
            out.append(b)
            break
    return bytes(out)


def _tag(field: int, wire_type: int) -> bytes:
    return _varint((field << 3) | wire_type)


def _bytes_field(field: int, data: bytes) -> bytes:
    return _tag(field, 2) + _varint(len(data)) + data


def _str_field(field: int, s: str) -> bytes:
    return _bytes_field(field, s.encode("utf-8"))


def _int64_field(field: int, val: int) -> bytes:
    return _tag(field, 0) + _varint(val)


def _float_field(field: int, val: float) -> bytes:
    return _tag(field, 5) + struct.pack("<f", float(val))


def _attr_float(name: str, val: float) -> bytes:
    return _str_field(1, name) + _float_field(2, val) + _int64_field(20, ATTR_FLOAT)


def _attr_int(name: str, val: int) -> bytes:
    return _str_field(1, name) + _int64_field(3, val) + _int64_field(20, ATTR_INT)


def _tensor_proto(name: str, arr: np.ndarray) -> bytes:
    f32 = np.ascontiguousarray(arr, dtype=np.float32)
    parts = [_int64_field(1, int(d)) for d in f32.shape]
    parts.append(_int64_field(2, ONNX_FLOAT))
    parts.append(_str_field(8, name))
    parts.append(_bytes_field(9, f32.tobytes(order="C")))
    return b"".join(parts)


def _value_info(name: str, dims: List[int | str]) -> bytes:
    dim_msgs = []
    for d in dims:
        if isinstance(d, int):
            dim_msgs.append(_bytes_field(1, _int64_field(1, d)))
        else:
            dim_msgs.append(_bytes_field(1, _str_field(2, str(d))))
    shape_proto = b"".join(dim_msgs)
    tensor_type = _int64_field(1, ONNX_FLOAT) + _bytes_field(2, shape_proto)
    type_proto = _bytes_field(1, tensor_type)
    return _str_field(1, name) + _bytes_field(2, type_proto)


def _node_proto(
    op_type: str,
    inputs: Iterable[str],
    outputs: Iterable[str],
    name: str,
    attrs: Iterable[bytes] = (),
) -> bytes:
    parts = [_str_field(1, inp) for inp in inputs]
    parts.extend(_str_field(2, out) for out in outputs)
    parts.append(_str_field(3, name))
    parts.append(_str_field(4, op_type))
    parts.extend(_bytes_field(5, a) for a in attrs)
    return b"".join(parts)


def _gelu_nodes(prefix: str, inp: str, out: str) -> List[bytes]:
    """Exact GELU matching ForsetiSlotGateNumpy._gelu: 0.5 * x * (1 + erf(x / sqrt(2)))."""
    scaled = f"{prefix}_scaled"
    erfed = f"{prefix}_erf"
    plus1 = f"{prefix}_plus1"
    mul_x = f"{prefix}_mul_x"
    return [
        _node_proto("Div", [inp, "const_sqrt2"], [scaled], f"{prefix}_div_sqrt2"),
        _node_proto("Erf", [scaled], [erfed], f"{prefix}_erf"),
        _node_proto("Add", [erfed, "const_one"], [plus1], f"{prefix}_add_one"),
        _node_proto("Mul", [inp, plus1], [mul_x], f"{prefix}_mul_inp"),
        _node_proto("Mul", [mul_x, "const_half"], [out], f"{prefix}_mul_half"),
    ]


def build_forseti_onnx_bytes(weights: Dict[str, np.ndarray]) -> bytes:
    total_params = sum(int(w.size) for w in weights.values())
    if total_params != EXPECTED_PARAM_COUNT:
        raise ValueError(f"Expected {EXPECTED_PARAM_COUNT} params, got {total_params}")

    initializers: List[bytes] = [
        _tensor_proto(name, arr) for name, arr in weights.items()
    ]
    initializers.extend([
        _tensor_proto("const_sqrt2", np.array(math.sqrt(2.0), dtype=np.float32)),
        _tensor_proto("const_one", np.array(1.0, dtype=np.float32)),
        _tensor_proto("const_half", np.array(0.5, dtype=np.float32)),
    ])

    gemm_attrs = [
        _attr_float("alpha", 1.0),
        _attr_float("beta", 1.0),
        _attr_int("transB", 1),
    ]
    ln_attrs = [
        _attr_int("axis", -1),
        _attr_float("epsilon", 1e-5),
    ]

    nodes: List[bytes] = [
        _node_proto(
            "Gemm",
            ["features", "proj.0.weight", "proj.0.bias"],
            ["h0"],
            "proj_linear",
            gemm_attrs,
        ),
        _node_proto(
            "LayerNormalization",
            ["h0", "proj.1.weight", "proj.1.bias"],
            ["h1"],
            "proj_ln",
            ln_attrs,
        ),
        *_gelu_nodes("proj_gelu", "h1", "h2"),
        _node_proto(
            "Gemm",
            ["h2", "block.0.weight", "block.0.bias"],
            ["b0"],
            "block_fc1",
            gemm_attrs,
        ),
        _node_proto(
            "LayerNormalization",
            ["b0", "block.1.weight", "block.1.bias"],
            ["b1"],
            "block_ln",
            ln_attrs,
        ),
        *_gelu_nodes("block_gelu", "b1", "b2"),
        _node_proto(
            "Gemm",
            ["b2", "block.4.weight", "block.4.bias"],
            ["b3"],
            "block_fc2",
            gemm_attrs,
        ),
        _node_proto("Add", ["h2", "b3"], ["h_res"], "residual_add"),
        _node_proto(
            "Gemm",
            ["h_res", "head.weight", "head.bias"],
            ["logits"],
            "head_linear",
            gemm_attrs,
        ),
    ]

    graph_parts = [_bytes_field(1, n) for n in nodes]
    graph_parts.append(_str_field(2, "forseti_slot_gate_f32"))
    graph_parts.extend(_bytes_field(5, init) for init in initializers)
    graph_parts.append(_bytes_field(11, _value_info("features", ["batch", 1540])))
    graph_parts.append(_bytes_field(12, _value_info("logits", ["batch", 4])))
    graph_proto = b"".join(graph_parts)

    opset_proto = _str_field(1, "") + _int64_field(2, 17)
    model_parts = [
        _int64_field(1, 8),  # ir_version = 8
        _str_field(2, "wm-forseti-cpu-exporter"),
        _str_field(3, "1.0.0"),
        _int64_field(5, 1),  # model_version = 1
        _bytes_field(7, graph_proto),
        _bytes_field(8, opset_proto),
    ]
    return b"".join(model_parts)


def make_deterministic_vectors(seed: int = 20261227, n_rand: int = 32) -> np.ndarray:
    rng = np.random.default_rng(seed)
    rows: List[np.ndarray] = [
        np.zeros(1540, dtype=np.float32),
        np.ones(1540, dtype=np.float32) * 0.05,
        np.ones(1540, dtype=np.float32) * -0.05,
    ]
    for i in range(n_rand):
        u = rng.normal(size=384).astype(np.float32)
        u /= max(float(np.linalg.norm(u)), 1e-12)
        v = rng.normal(size=384).astype(np.float32)
        if i % 3 == 0:
            # Near-duplicate / confirmation-like vector
            v = u + 0.08 * v
        v /= max(float(np.linalg.norm(v)), 1e-12)
        lex = np.array(
            [
                float(i % 2 == 0),
                float(rng.uniform(0.0, 1.0)),
                float(i % 4 == 0),
                float(i % 5 == 0),
            ],
            dtype=np.float32,
        )
        rows.append(np.concatenate([u, v, np.abs(u - v), u * v, lex], axis=-1).astype(np.float32))
    return np.stack(rows, axis=0)


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def verify_parity(
    gate: ForsetiSlotGateNumpy,
    onnx_path: Path,
    temp_cal: float = 0.15,
    max_diff_limit: float = 1e-3,
) -> Dict[str, object]:
    opts = ort.SessionOptions()
    opts.intra_op_num_threads = 1
    opts.inter_op_num_threads = 1
    sess = ort.InferenceSession(
        str(onnx_path),
        sess_options=opts,
        providers=["CPUExecutionProvider"],
    )
    active_providers = sess.get_providers()
    if active_providers != ["CPUExecutionProvider"]:
        raise RuntimeError(f"Expected strictly CPUExecutionProvider, got {active_providers}")

    x = make_deterministic_vectors()
    np_logits = gate.logits(x).astype(np.float32)
    np_probs = gate.predict_probs(x).astype(np.float32)

    # Batch run
    ort_logits_batch = sess.run(["logits"], {"features": x})[0].astype(np.float32)
    # Single-sample run (B=1)
    ort_logits_single = np.concatenate(
        [sess.run(["logits"], {"features": x[i : i + 1]})[0].astype(np.float32) for i in range(x.shape[0])],
        axis=0,
    )

    def softmax_temp(z: np.ndarray) -> np.ndarray:
        scaled = z / max(temp_cal, 1e-4)
        scaled = scaled - np.max(scaled, axis=-1, keepdims=True)
        e = np.exp(scaled)
        return (e / np.clip(np.sum(e, axis=-1, keepdims=True), 1e-12, None)).astype(np.float32)

    ort_probs_batch = softmax_temp(ort_logits_batch)
    diff_logits_batch = np.abs(ort_logits_batch - np_logits)
    diff_logits_single = np.abs(ort_logits_single - np_logits)
    diff_probs_batch = np.abs(ort_probs_batch - np_probs)

    max_abs_diff_logits = float(np.max(diff_logits_batch))
    max_abs_diff_logits_single = float(np.max(diff_logits_single))
    mean_abs_diff_logits = float(np.mean(diff_logits_batch))
    max_abs_diff_probs = float(np.max(diff_probs_batch))
    argmax_matches = int(np.sum(np.argmax(ort_logits_batch, axis=-1) == np.argmax(np_logits, axis=-1)))

    if max_abs_diff_logits >= max_diff_limit or max_abs_diff_logits_single >= max_diff_limit:
        raise AssertionError(
            f"ONNX parity failed: max_abs_diff_logits={max_abs_diff_logits:.3e}, "
            f"single={max_abs_diff_logits_single:.3e} >= {max_diff_limit:.3e}"
        )
    if max_abs_diff_probs >= max_diff_limit:
        raise AssertionError(
            f"ONNX prob parity failed: max_abs_diff_probs={max_abs_diff_probs:.3e} >= {max_diff_limit:.3e}"
        )

    return {
        "providers": active_providers,
        "num_vectors": int(x.shape[0]),
        "input_shape": list(x.shape),
        "output_shape": list(ort_logits_batch.shape),
        "max_abs_diff_logits_batch": max_abs_diff_logits,
        "max_abs_diff_logits_single": max_abs_diff_logits_single,
        "mean_abs_diff_logits": mean_abs_diff_logits,
        "max_abs_diff_probs": max_abs_diff_probs,
        "argmax_matches": argmax_matches,
        "temp_cal": temp_cal,
        "vectors": x,
        "np_logits": np_logits,
        "np_probs": np_probs,
        "ort_logits": ort_logits_batch,
    }


def main() -> None:
    ap = argparse.ArgumentParser()
    ap.add_argument("--ckpt", default=DEFAULT_CKPT)
    ap.add_argument(
        "--out-onnx",
        default=os.path.expanduser(
            "~/SharedWorkspace/drafts/hf_credits_exec_dec21/wave6b_forseti_out/forseti_slot_gate_f32.onnx"
        ),
    )
    ap.add_argument("--mirror-onnx", default="")
    ap.add_argument("--temp-cal", type=float, default=0.15)
    ap.add_argument("--emit-fixture-json", default="")
    args = ap.parse_args()

    ckpt_path = Path(args.ckpt).expanduser().resolve()
    gate = ForsetiSlotGateNumpy(ckpt_path, temp_cal=args.temp_cal)
    onnx_bytes = build_forseti_onnx_bytes(gate.weights)
    onnx_sha = sha256_bytes(onnx_bytes)

    out_onnx = Path(args.out_onnx).expanduser().resolve()
    out_onnx.parent.mkdir(parents=True, exist_ok=True)
    out_onnx.write_bytes(onnx_bytes)

    if args.mirror_onnx:
        mirror = Path(args.mirror_onnx).expanduser().resolve()
        mirror.parent.mkdir(parents=True, exist_ok=True)
        mirror.write_bytes(onnx_bytes)

    parity = verify_parity(gate, out_onnx, temp_cal=args.temp_cal)

    if args.emit_fixture_json:
        fix_path = Path(args.emit_fixture_json).expanduser().resolve()
        fix_path.parent.mkdir(parents=True, exist_ok=True)
        cases = []
        for idx in range(min(8, int(parity["num_vectors"]))):
            cases.append({
                "index": idx,
                "features": parity["vectors"][idx].tolist(),
                "numpy_logits": parity["np_logits"][idx].tolist(),
                "numpy_probs": parity["np_probs"][idx].tolist(),
                "expected_label": LABELS[int(np.argmax(parity["np_probs"][idx]))],
            })
        fix_path.write_text(
            json.dumps(
                {
                    "ckpt_sha256": gate.ckpt_sha256,
                    "onnx_sha256": onnx_sha,
                    "temp_cal": args.temp_cal,
                    "labels": LABELS,
                    "cases": cases,
                },
                indent=2,
            ),
            encoding="utf-8",
        )

    report = {
        "ckpt_path": str(ckpt_path),
        "ckpt_sha256": gate.ckpt_sha256,
        "param_count": EXPECTED_PARAM_COUNT,
        "onnx_path": str(out_onnx),
        "onnx_bytes": len(onnx_bytes),
        "onnx_sha256": onnx_sha,
        "providers": parity["providers"],
        "num_vectors": parity["num_vectors"],
        "max_abs_diff_logits_batch": parity["max_abs_diff_logits_batch"],
        "max_abs_diff_logits_single": parity["max_abs_diff_logits_single"],
        "mean_abs_diff_logits": parity["mean_abs_diff_logits"],
        "max_abs_diff_probs": parity["max_abs_diff_probs"],
        "argmax_matches": parity["argmax_matches"],
    }
    print(json.dumps(report, indent=2))


if __name__ == "__main__":
    main()

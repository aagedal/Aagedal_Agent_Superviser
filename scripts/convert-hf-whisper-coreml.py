#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.10,<3.13"
# dependencies = [
#   "torch>=2.5.0,<2.6.0",
#   "transformers>=4.44.0,<5.0.0",
#   "coremltools>=8.0,<9.0",
#   "numpy>=1.26.0,<2.2.0",
#   "safetensors>=0.4.0",
# ]
# ///
"""Convert any Hugging Face Whisper checkpoint into a whisper.cpp Core ML ANE encoder bundle.

Produces:
  - <out-dir>/ggml-<name>-encoder.mlmodelc/        (compiled Core ML bundle for whisper.cpp)
  - <out-dir>/ggml-<name>-encoder.mlmodelc.zip     (upload-ready zip matching whisper.cpp layout)

Usage example:
  uv run scripts/convert-hf-whisper-coreml.py \
      --repo NbAiLab/nb-whisper-large \
      --name nb-whisper-large \
      --out-dir target/coreml-encoders
"""

from __future__ import annotations

import argparse
import os
import shutil
import subprocess
import sys
import time
import zipfile
from pathlib import Path

import coremltools as ct
import numpy as np
import torch
import torch.nn.functional as F
from torch import Tensor, nn
from transformers import WhisperModel


class LayerNormANE(nn.Module):
    """Channel-first LayerNorm over dim=1 for 4D (B, C, 1, S) ANE tensors."""

    def __init__(self, num_channels: int, eps: float = 1e-5):
        super().__init__()
        self.weight = nn.Parameter(torch.ones(num_channels))
        self.bias = nn.Parameter(torch.zeros(num_channels))
        self.eps = eps

    def forward(self, x: Tensor) -> Tensor:
        mean = x.mean(dim=1, keepdim=True)
        centered = x - mean
        var = centered.pow(2).mean(dim=1, keepdim=True)
        normed = centered * torch.rsqrt(var + self.eps)
        return normed * self.weight.view(1, -1, 1, 1) + self.bias.view(1, -1, 1, 1)


class MultiHeadAttentionANE(nn.Module):
    """ANE-optimized multi-head self-attention using 1x1 Conv2d and split-head einsum.

    Mirrors upstream whisper.cpp/models/convert-whisper-to-coreml.py's MultiHeadAttentionANE.
    """

    def __init__(self, n_state: int, n_head: int, k_bias: bool = False):
        super().__init__()
        self.n_head = n_head
        self.query = nn.Conv2d(n_state, n_state, kernel_size=1, bias=True)
        self.key = nn.Conv2d(n_state, n_state, kernel_size=1, bias=k_bias)
        self.value = nn.Conv2d(n_state, n_state, kernel_size=1, bias=True)
        self.out = nn.Conv2d(n_state, n_state, kernel_size=1, bias=True)

    def forward(self, x: Tensor) -> Tensor:
        q = self.query(x)
        k = self.key(x)
        v = self.value(x)

        _, dim, _, _ = q.size()
        dim_per_head = dim // self.n_head
        scale = float(dim_per_head) ** -0.5
        q = q * scale

        mh_q = q.split(dim_per_head, dim=1)
        mh_k = k.transpose(1, 3).split(dim_per_head, dim=3)
        mh_v = v.split(dim_per_head, dim=1)

        mh_qk = [
            torch.einsum("bchq,bkhc->bkhq", [qi, ki])
            for qi, ki in zip(mh_q, mh_k)
        ]
        attn_weights = [aw.softmax(dim=1) for aw in mh_qk]
        attn = [
            torch.einsum("bkhq,bchk->bchq", wi, vi)
            for wi, vi in zip(attn_weights, mh_v)
        ]
        attn_cat = torch.cat(attn, dim=1)
        return self.out(attn_cat)


class ResidualAttentionBlockANE(nn.Module):
    def __init__(self, n_state: int, n_head: int, ffn_dim: int, k_bias: bool = False):
        super().__init__()
        self.attn_ln = LayerNormANE(n_state)
        self.attn = MultiHeadAttentionANE(n_state, n_head, k_bias=k_bias)
        self.mlp_ln = LayerNormANE(n_state)
        self.mlp = nn.Sequential(
            nn.Conv2d(n_state, ffn_dim, kernel_size=1),
            nn.GELU(),
            nn.Conv2d(ffn_dim, n_state, kernel_size=1),
        )

    def forward(self, x: Tensor) -> Tensor:
        x = x + self.attn(self.attn_ln(x))
        x = x + self.mlp(self.mlp_ln(x))
        return x


class AudioEncoderANE(nn.Module):
    """ANE-optimized Whisper audio encoder compatible with whisper.cpp Core ML runtime.

    Input:  logmel_data of shape (1, n_mels, 3000), float32
    Output: output      of shape (1, n_audio_ctx, d_model), float32
    """

    def __init__(
        self,
        n_mels: int,
        n_ctx: int,
        n_state: int,
        n_head: int,
        n_layer: int,
        ffn_dim: int,
        k_bias: bool = False,
    ):
        super().__init__()
        self.conv1 = nn.Conv1d(n_mels, n_state, kernel_size=3, padding=1)
        self.conv2 = nn.Conv1d(n_state, n_state, kernel_size=3, stride=2, padding=1)
        self.register_buffer("positional_embedding", torch.zeros(n_ctx, n_state))
        self.blocks = nn.ModuleList(
            [
                ResidualAttentionBlockANE(n_state, n_head, ffn_dim, k_bias=k_bias)
                for _ in range(n_layer)
            ]
        )
        self.ln_post = LayerNormANE(n_state)

    def forward(self, x: Tensor) -> Tensor:
        x = F.gelu(self.conv1(x))
        x = F.gelu(self.conv2(x))
        # (B, C, T) + (C, T) -> (B, C, 1, T) for ANE 4D ops
        x = (x + self.positional_embedding.transpose(0, 1)).to(x.dtype).unsqueeze(2)
        for block in self.blocks:
            x = block(x)
        x = self.ln_post(x)
        # Back to whisper.cpp expected (1, n_audio_ctx, d_model)
        return x.squeeze(2).transpose(1, 2)


def copy_linear_to_conv2d(dst: nn.Conv2d, src: nn.Linear) -> None:
    with torch.no_grad():
        dst.weight.copy_(src.weight.detach()[:, :, None, None])
        if dst.bias is not None and src.bias is not None:
            dst.bias.copy_(src.bias.detach())


def copy_layernorm(dst: LayerNormANE, src: nn.LayerNorm) -> None:
    with torch.no_grad():
        dst.weight.copy_(src.weight.detach())
        dst.bias.copy_(src.bias.detach())
        dst.eps = float(src.eps)


def build_ane_encoder_from_hf(hf_encoder: nn.Module, config) -> AudioEncoderANE:
    first_k = hf_encoder.layers[0].self_attn.k_proj
    has_k_bias = first_k.bias is not None

    ane = AudioEncoderANE(
        n_mels=config.num_mel_bins,
        n_ctx=config.max_source_positions,
        n_state=config.d_model,
        n_head=config.encoder_attention_heads,
        n_layer=config.encoder_layers,
        ffn_dim=config.encoder_ffn_dim,
        k_bias=has_k_bias,
    ).eval()

    with torch.no_grad():
        ane.conv1.weight.copy_(hf_encoder.conv1.weight.detach())
        ane.conv1.bias.copy_(hf_encoder.conv1.bias.detach())
        ane.conv2.weight.copy_(hf_encoder.conv2.weight.detach())
        ane.conv2.bias.copy_(hf_encoder.conv2.bias.detach())
        ane.positional_embedding.copy_(hf_encoder.embed_positions.weight.detach())

        for ane_blk, hf_blk in zip(ane.blocks, hf_encoder.layers):
            copy_layernorm(ane_blk.attn_ln, hf_blk.self_attn_layer_norm)
            copy_linear_to_conv2d(ane_blk.attn.query, hf_blk.self_attn.q_proj)
            copy_linear_to_conv2d(ane_blk.attn.key, hf_blk.self_attn.k_proj)
            copy_linear_to_conv2d(ane_blk.attn.value, hf_blk.self_attn.v_proj)
            copy_linear_to_conv2d(ane_blk.attn.out, hf_blk.self_attn.out_proj)

            copy_layernorm(ane_blk.mlp_ln, hf_blk.final_layer_norm)
            copy_linear_to_conv2d(ane_blk.mlp[0], hf_blk.fc1)
            copy_linear_to_conv2d(ane_blk.mlp[2], hf_blk.fc2)

        copy_layernorm(ane.ln_post, hf_encoder.layer_norm)

    return ane


def zip_mlmodelc(bundle_dir: Path, zip_path: Path) -> None:
    if zip_path.exists():
        zip_path.unlink()
    bundle_name = bundle_dir.name
    with zipfile.ZipFile(zip_path, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6) as zf:
        for root, dirs, files in os.walk(bundle_dir):
            dirs.sort()
            files.sort()
            root_path = Path(root)
            for fname in files:
                if fname == ".DS_Store":
                    continue
                full = root_path / fname
                rel = Path(bundle_name) / full.relative_to(bundle_dir)
                zf.write(full, arcname=str(rel))


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Convert a Hugging Face Whisper encoder into a whisper.cpp Core ML ANE .mlmodelc bundle."
    )
    parser.add_argument(
        "--repo",
        required=True,
        help="Hugging Face repo ID or local directory (e.g. NbAiLab/nb-whisper-large)",
    )
    parser.add_argument(
        "--name",
        required=True,
        help="Output stem without ggml- prefix or -encoder suffix (e.g. nb-whisper-large)",
    )
    parser.add_argument(
        "--out-dir",
        default="target/coreml-encoders",
        help="Directory to write .mlmodelc and .mlmodelc.zip",
    )
    parser.add_argument(
        "--precision",
        choices=["fp16", "fp32"],
        default="fp16",
        help="Core ML MLProgram compute precision (fp16 recommended for ANE & ~50%% smaller size)",
    )
    parser.add_argument(
        "--keep-mlpackage",
        action="store_true",
        help="Keep intermediate .mlpackage directory after compiling .mlmodelc",
    )
    parser.add_argument(
        "--skip-coreml-verify",
        action="store_true",
        help="Skip running a Core ML prediction parity check after conversion",
    )
    parser.add_argument(
        "--no-zip",
        action="store_true",
        help="Skip creating the .mlmodelc.zip archive",
    )
    args = parser.parse_args()

    out_dir = Path(args.out_dir).resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    t0 = time.monotonic()
    print(f"[1/6] Loading Hugging Face Whisper model: {args.repo}")
    hf_model = WhisperModel.from_pretrained(args.repo, torch_dtype=torch.float32)
    hf_encoder = hf_model.encoder.eval().cpu()
    cfg = hf_model.config
    print(
        f"      dims: n_mels={cfg.num_mel_bins}, n_ctx={cfg.max_source_positions}, "
        f"d_model={cfg.d_model}, heads={cfg.encoder_attention_heads}, "
        f"layers={cfg.encoder_layers}, ffn={cfg.encoder_ffn_dim}"
    )

    print("[2/6] Building ANE-optimized AudioEncoderANE and copying weights...")
    ane_encoder = build_ane_encoder_from_hf(hf_encoder, cfg)

    # Strict numerical parity check between HF WhisperEncoder and our AudioEncoderANE
    torch.manual_seed(42)
    input_shape = (1, cfg.num_mel_bins, cfg.max_source_positions * 2)
    test_mel = torch.randn(input_shape, dtype=torch.float32)
    with torch.no_grad():
        ref_out = hf_encoder(test_mel).last_hidden_state
        ane_out = ane_encoder(test_mel)
    max_diff = float((ref_out - ane_out).abs().max().item())
    mean_diff = float((ref_out - ane_out).abs().mean().item())
    print(f"      PyTorch parity check: max_abs_diff={max_diff:.2e}, mean_abs_diff={mean_diff:.2e}")
    if max_diff > 1e-3:
        print(f"ERROR: ANE encoder output diverges from HF reference (max_abs_diff={max_diff})", file=sys.stderr)
        return 1

    # Free HF decoder & encoder memory before Core ML conversion
    del hf_encoder
    del hf_model

    print(f"[3/6] Tracing & converting to Core ML MLProgram ({args.precision})...")
    with torch.no_grad():
        traced = torch.jit.trace(ane_encoder, test_mel)

    compute_precision = (
        ct.precision.FLOAT16 if args.precision == "fp16" else ct.precision.FLOAT32
    )
    mlmodel = ct.convert(
        traced,
        convert_to="mlprogram",
        minimum_deployment_target=ct.target.macOS13,
        inputs=[ct.TensorType(name="logmel_data", shape=input_shape, dtype=np.float32)],
        outputs=[ct.TensorType(name="output", dtype=np.float32)],
        compute_units=ct.ComputeUnit.ALL,
        compute_precision=compute_precision,
    )

    mlpackage_path = out_dir / f"coreml-encoder-{args.name}.mlpackage"
    if mlpackage_path.exists():
        shutil.rmtree(mlpackage_path)
    mlmodel.save(str(mlpackage_path))
    print(f"      saved {mlpackage_path}")

    if not args.skip_coreml_verify:
        print("[4/6] Verifying Core ML runtime output parity (CPU_AND_NE)...")
        loaded = ct.models.MLModel(
            str(mlpackage_path),
            compute_units=ct.ComputeUnit.CPU_AND_NE,
        )
        pred = loaded.predict({"logmel_data": test_mel.numpy()})["output"]
        ref_np = ref_out.numpy()
        diff = np.abs(pred - ref_np)
        cos = float(
            np.dot(pred.ravel(), ref_np.ravel())
            / (np.linalg.norm(pred.ravel()) * np.linalg.norm(ref_np.ravel()) + 1e-12)
        )
        print(
            f"      Core ML parity: shape={pred.shape}, dtype={pred.dtype}, "
            f"cosine_sim={cos:.6f}, mean_abs_diff={diff.mean():.4f}, max_abs_diff={diff.max():.4f}"
        )
        if not np.isfinite(pred).all() or cos < 0.995:
            print("ERROR: Core ML prediction failed parity/finiteness check!", file=sys.stderr)
            return 1
        del loaded
    else:
        print("[4/6] Skipping Core ML verification (--skip-coreml-verify)")

    print("[5/6] Compiling .mlpackage -> .mlmodelc via xcrun coremlcompiler...")
    compiled_tmp = out_dir / f"coreml-encoder-{args.name}.mlmodelc"
    final_bundle = out_dir / f"ggml-{args.name}-encoder.mlmodelc"
    if compiled_tmp.exists():
        shutil.rmtree(compiled_tmp)
    if final_bundle.exists():
        shutil.rmtree(final_bundle)

    subprocess.run(
        ["xcrun", "coremlcompiler", "compile", str(mlpackage_path), str(out_dir)],
        check=True,
    )
    compiled_tmp.rename(final_bundle)

    if not args.keep_mlpackage and mlpackage_path.exists():
        shutil.rmtree(mlpackage_path)

    bundle_bytes = sum(p.stat().st_size for p in final_bundle.rglob("*") if p.is_file())
    print(f"      compiled {final_bundle} ({bundle_bytes / (1024 * 1024):.1f} MiB)")

    if not args.no_zip:
        zip_path = out_dir / f"ggml-{args.name}-encoder.mlmodelc.zip"
        print(f"[6/6] Packaging {zip_path.name}...")
        zip_mlmodelc(final_bundle, zip_path)
        zip_bytes = zip_path.stat().st_size
        print(f"      created {zip_path} ({zip_bytes / (1024 * 1024):.1f} MiB)")
    else:
        print("[6/6] Skipping zip (--no-zip)")

    elapsed = time.monotonic() - t0
    print(f"Done in {elapsed:.1f}s.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

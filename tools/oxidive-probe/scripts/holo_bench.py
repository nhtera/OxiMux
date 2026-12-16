#!/usr/bin/env python3
"""Time a local pointing model (Holo 3.1 0.8B on MLX) on this Mac.

Asks the model where to click for one target, on several sizes of the same
screenshot: the full frame, shrunk copies, and native-resolution crops. Reports time to
the first token and to the full answer for each, so we know what a local
"point at it" step costs here and how much a smaller picture buys.

    pip install -U mlx-vlm
    python3 scripts/holo_bench.py --target "the Apple menu"
    python3 scripts/holo_bench.py --image shot.png --target "the Save button" --runs 5

Apple Silicon only. Not run by the author: it was written on Linux.
"""
import argparse
import json
import re
import subprocess
import sys
import tempfile
import time
from pathlib import Path

# Modelled on H Company's documented localization prompt (hub.hcompany.ai,
# "Element localization"). Check the Hcompany/Holo-3.1-0.8B model card and
# pass --prompt if its wording differs: accuracy depends on it, timing barely.
PROMPT = (
    "Localize an element on the GUI image according to the provided target and output a click position.\n"
    ' * You must output a valid JSON following the format: {{"x": <int 0-1000>, "y": <int 0-1000>}}\n'
    " Your target is: {target}"
)


def variants(path: Path, tmp: Path, widths, crop_w):
    """The full frame, the frame shrunk to each width, and top-left crops.

    Time is spent reading the picture, so the question is how small it can
    get before the click goes wrong.
    """
    from PIL import Image

    img = Image.open(path).convert("RGB")
    w, h = img.size
    out = [(f"full {w}x{h}", path, (0, 0, w, h))]
    for tw in widths:
        if tw >= w:
            continue
        f = tmp / f"w{tw}.png"
        img.resize((tw, h * tw // w), Image.BILINEAR).save(f)
        out.append((f"shrunk to {tw} wide", f, (0, 0, w, h)))
    # Crops keep native sharpness: the case where we already know roughly
    # where the target is (near the last click, or inside a changed box).
    for cw in crop_w:
        if cw >= w:
            continue
        ch = min(h, cw * 5 // 8)
        f = tmp / f"c{cw}.png"
        img.crop((0, 0, cw, ch)).save(f)
        out.append((f"crop {cw}x{ch} top-left", f, (0, 0, cw, ch)))
    return out, (w, h)


def run_once(model, processor, prompt, image):
    """Returns (seconds to first token, seconds total, text, prompt tokens)."""
    t0 = time.perf_counter()
    first, text, ptoks = None, "", None
    try:
        from mlx_vlm import stream_generate

        for chunk in stream_generate(model, processor, prompt, [str(image)], max_tokens=32, temperature=0.0):
            if first is None:
                first = time.perf_counter() - t0
            text += getattr(chunk, "text", str(chunk))
            ptoks = getattr(chunk, "prompt_tokens", ptoks)
    except ImportError:
        from mlx_vlm import generate

        res = generate(model, processor, prompt, [str(image)], max_tokens=32, temperature=0.0, verbose=False)
        text = getattr(res, "text", str(res))
        ptoks = getattr(res, "prompt_tokens", None)
    total = time.perf_counter() - t0
    return first, total, text.strip(), ptoks


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--model", default="mlx-community/Holo-3.1-0.8B-8bit")
    ap.add_argument("--image", help="screenshot to use; default takes one now")
    ap.add_argument("--target", default="the Apple menu in the top-left corner")
    ap.add_argument("--prompt", help="override the prompt; {target} is filled in")
    ap.add_argument("--runs", type=int, default=5)
    ap.add_argument("--widths", default="1512,1024,768,512", help="shrink the full frame to these widths")
    ap.add_argument("--crops", default="1024,640,384", help="native-resolution crops of these widths")
    ap.add_argument("--no-full", action="store_true", help="skip the full frame (slow on a Retina screenshot)")
    a = ap.parse_args()

    try:
        from mlx_vlm import load
        from mlx_vlm.prompt_utils import apply_chat_template
        from mlx_vlm.utils import load_config
    except ImportError:
        sys.exit("mlx-vlm is missing: pip install -U mlx-vlm")

    with tempfile.TemporaryDirectory() as d:
        tmp = Path(d)
        if a.image:
            shot = Path(a.image)
        else:
            shot = tmp / "shot.png"
            subprocess.run(["screencapture", "-x", str(shot)], check=True)
        ints = lambda v: [int(x) for x in v.split(",") if x]
        frames, (w, h) = variants(shot, tmp, ints(a.widths), ints(a.crops))
        if a.no_full:
            frames = frames[1:]

        t = time.perf_counter()
        model, processor = load(a.model)
        config = load_config(a.model)
        print(f"model {a.model} loaded in {time.perf_counter() - t:.1f} s; screenshot {w}x{h}; target: {a.target}")
        prompt = apply_chat_template(processor, config, (a.prompt or PROMPT).format(target=a.target), num_images=1)

        print(f"{'picture':<28}{'prompt tok':>11}{'first token':>13}{'full answer':>13}   click (screen px)")
        for name, path, (ox, oy, fw, fh) in frames:
            run_once(model, processor, prompt, path)  # warm-up, not counted
            firsts, totals, text, ptoks = [], [], "", None
            for _ in range(a.runs):
                first, total, text, ptoks = run_once(model, processor, prompt, path)
                if first is not None:
                    firsts.append(first)
                totals.append(total)
            med = lambda v: f"{sorted(v)[len(v) // 2] * 1e3:.0f} ms" if v else "-"
            m = re.search(r"\{[^{}]*\}", text)
            try:
                p = json.loads(m.group(0)) if m else None
                click = f"({ox + p['x'] * fw // 1000}, {oy + p['y'] * fh // 1000})" if p else f"unparsed: {text[:40]!r}"
            except (ValueError, KeyError, TypeError):
                click = f"unparsed: {text[:40]!r}"
            print(f"{name:<28}{str(ptoks or '-'):>11}{med(firsts):>13}{med(totals):>13}   {click}")
    print("\nMedians over", a.runs, "runs after one warm-up. Pass: full answer under 400 ms on some picture size, with the click on the target.")


if __name__ == "__main__":
    main()

# oxidive-probe

Small benchmarks that check whether a Skydive-style loop holds up before any
of it is built into OxiMux: take a live picture of the screen, act the moment
the model has written an action, wait for the screen to settle instead of
sleeping, and send the model only what changed.

It is a standalone crate with its own lock file. It is not a member of the
OxiMux workspace and none of the workspace gates build it.

```
cd tools/oxidive-probe
cargo build --release
B=target/release/oxidive-probe
```

| Command | What it measures | Needs |
|---|---|---|
| `$B capture` | Time to grab one full frame | macOS: Screen Recording permission |
| `$B pipeline` | Tile diff, fingerprint, shrink + JPEG, bytes sent for a full frame vs the changed box. `--synthetic` uses a 2880x1800 made-up frame | same |
| `$B loop --keys --near 0` | Act, settle, diff against `assets/target.html`, whose true response time per step is known. Compares with fixed sleeps | Screen Recording + Accessibility |
| `$B stream-sim` | A local stand-in model: how much sooner actions start when each tool call runs as its JSON closes | nothing |
| `$B models --filter flash,mini,haiku` | Model ids on the endpoint | network |
| `$B model --models a,b` | A real model: screenshot in, streamed tool calls out. Headers, first delta, first action ready, whole reply; cold and warm connection | `AI_GATEWAY_API_KEY` (Vercel AI Gateway; `--base` and `--key-env` point it elsewhere) |
| `$B ax` | macOS only: walk the frontmost app's Accessibility tree, and read just the focused element | Accessibility permission |

## Local pointing model

`scripts/holo_bench.py` times Holo 3.1 0.8B on MLX (Apple Silicon): where to
click for one target, on the full screenshot, a half-size copy and a crop.

```
pip install -U mlx-vlm
python3 scripts/holo_bench.py --target "the Apple menu"
```

It was written on Linux and has not been run.

## Gemini Live as the planner

`scripts/gemini_live_bench.py` opens one Gemini Live session, sends a
screenshot and a typed request, and times the first tool call.

```
pip install -U google-genai pillow
export GEMINI_API_KEY=...
python3 scripts/gemini_live_bench.py
```

Needs AI Studio credits on the key. Run on an M4 Pro with google-genai 3.10.

## The loop test

Open `assets/target.html` in a browser, full screen, and reload it before each
run so it starts at step 0. Each step answers after a known delay and then
animates for 180 ms. While it waits it shows a spinner, nothing at all, or a
"pressed" mark that appears at once and then sits still.

- Linux: `loop` clicks at `--x 900 --y 500`; pass `--near 150` so a change
  only around the click counts as feedback, not as the answer.
- macOS: `loop --keys` presses Space after a 5 second countdown (focus the
  browser in that time). There is no click point with keys, so `--near` does
  nothing and the "feedback" steps show nothing extra; use it to compare
  settle against fixed sleeps on real ScreenCaptureKit frames.

`PROBE_TRACE=1` prints every changed region with its time.

## What is and is not checked

`cargo test` covers the tile diff, the JPEG crop and the streaming tool-call
assembler (including a mock SSE server). The Linux path was run under Xvfb
with Chromium. The macOS path (`platform_macos.rs`) only type-checks from
Linux (`cargo check --target aarch64-apple-darwin`); it has not been run.

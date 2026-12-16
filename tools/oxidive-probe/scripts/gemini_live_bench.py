#!/usr/bin/env python3
"""Time Gemini Live as Oxidive's planner: screenshot in, first action out.

Opens one Live session, sends a screenshot and a short typed request, and
measures how long until the model's first tool call arrives. Repeats on the
same session, so run 1 shows a cold session and the rest a warm one.

    pip install -U google-genai pillow
    export GEMINI_API_KEY=...        # or GOOGLE_API_KEY; never print it
    python3 scripts/gemini_live_bench.py
    python3 scripts/gemini_live_bench.py --model gemini-3.8-live --width 768 --runs 6

Run on an M4 Pro on 2026-12-16 with google-genai 3.10. The Live
calls (send_realtime_input, send_tool_response, tool_call) may still need
changes for other google-genai versions.
"""
import argparse
import asyncio
import io
import os
import subprocess
import sys
import tempfile
import time
from pathlib import Path

TASKS = [
    "Open the Apple menu.",
    "Open Spotlight search.",
    "Click the Wi-Fi icon in the menu bar.",
    "Open the File menu of the frontmost app.",
    "Click the clock in the menu bar.",
    "Open the Edit menu of the frontmost app.",
]

SYSTEM = (
    "You control a Mac for the user. Act only by calling tools, at once, without speaking first. "
    "For a click give the visible name of the control as label; x and y are your best guess on a 0-999 grid."
)


def tools():
    def fn(name, desc, props, req):
        return {"name": name, "description": desc, "parameters": {"type": "OBJECT", "properties": props, "required": req}}

    i, s = {"type": "INTEGER"}, {"type": "STRING"}
    return [
        {
            "function_declarations": [
                fn("click", "Click a control on screen.", {"x": i, "y": i, "label": s}, ["x", "y", "label"]),
                fn("type_text", "Type text into the focused field.", {"text": s}, ["text"]),
                fn("key", "Press a key or chord such as cmd+space.", {"combo": s}, ["combo"]),
                fn("done", "The request is complete.", {"summary": s}, ["summary"]),
            ]
        }
    ]


def screenshot(path, width):
    from PIL import Image

    if path:
        img = Image.open(path).convert("RGB")
    else:
        with tempfile.TemporaryDirectory() as d:
            p = Path(d) / "s.png"
            subprocess.run(["screencapture", "-x", str(p)], check=True)
            img = Image.open(p).convert("RGB")
            img.load()
    w, h = img.size
    if w > width:
        img = img.resize((width, h * width // w), Image.BILINEAR)
    buf = io.BytesIO()
    img.save(buf, "JPEG", quality=60)
    return buf.getvalue(), (w, h), img.size


async def one_turn(session, types, jpeg, task, timeout):
    """Returns a dict of seconds from the request to each first event."""
    await session.send_realtime_input(video=types.Blob(data=jpeg, mime_type="image/jpeg"))
    t0 = time.perf_counter()
    await session.send_realtime_input(text=task)
    out = {"first_event": None, "first_audio": None, "first_call": None, "calls": [], "said": ""}

    async def read():
        async for r in session.receive():
            now = time.perf_counter() - t0
            if out["first_event"] is None:
                out["first_event"] = now
            sc = getattr(r, "server_content", None)
            if sc is not None:
                mt = getattr(sc, "model_turn", None)
                for part in (getattr(mt, "parts", None) or []):
                    if getattr(part, "inline_data", None) is not None and out["first_audio"] is None:
                        out["first_audio"] = now
                tr = getattr(sc, "output_transcription", None)
                if tr is not None and getattr(tr, "text", None):
                    out["said"] += tr.text
            tc = getattr(r, "tool_call", None)
            if tc is not None and getattr(tc, "function_calls", None):
                if out["first_call"] is None:
                    out["first_call"] = now
                answers = []
                for fc in tc.function_calls:
                    out["calls"].append(f"{fc.name}({dict(fc.args or {})})@{now * 1e3:.0f}")
                    answers.append(types.FunctionResponse(id=fc.id, name=fc.name, response={"result": "ok"}))
                await session.send_tool_response(function_responses=answers)
                if any(fc.name in ("done", "click", "key", "type_text") for fc in tc.function_calls):
                    return  # one action is what we are timing
            if sc is not None and getattr(sc, "turn_complete", False):
                return

    try:
        await asyncio.wait_for(read(), timeout)
    except asyncio.TimeoutError:
        out["said"] += " [timed out]"
    return out


async def drain(session, seconds):
    """Let the rest of a turn (speech after the tool result) finish."""

    async def read():
        async for r in session.receive():
            sc = getattr(r, "server_content", None)
            if sc is not None and getattr(sc, "turn_complete", False):
                return

    try:
        await asyncio.wait_for(read(), seconds)
    except asyncio.TimeoutError:
        pass


async def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--model", default="gemini-3.8-live")
    ap.add_argument("--image", help="screenshot to use; default takes one now")
    ap.add_argument("--width", type=int, default=1024)
    ap.add_argument("--runs", type=int, default=6)
    ap.add_argument("--timeout", type=float, default=15.0)
    a = ap.parse_args()

    if not (os.environ.get("GEMINI_API_KEY") or os.environ.get("GOOGLE_API_KEY")):
        sys.exit("set GEMINI_API_KEY (or GOOGLE_API_KEY) first")
    try:
        from google import genai
        from google.genai import types
    except ImportError:
        sys.exit("google-genai is missing: pip install -U google-genai pillow")

    jpeg, full, sent = screenshot(a.image, a.width)
    print(f"model {a.model}; screenshot {full[0]}x{full[1]} sent as {sent[0]}x{sent[1]} JPEG, {len(jpeg)} bytes")
    config = {
        "response_modalities": ["AUDIO"],
        "output_audio_transcription": {},
        "system_instruction": SYSTEM,
        "tools": tools(),
    }
    # The default API version in google-genai 3.x has no Live endpoint (404); v1beta does.
    client = genai.Client(http_options={"api_version": "v1beta"})
    t = time.perf_counter()
    async with client.aio.live.connect(model=a.model, config=config) as session:
        print(f"session open in {(time.perf_counter() - t) * 1e3:.0f} ms")
        ms = lambda v: "-" if v is None else f"{v * 1e3:.0f}"
        firsts = []
        print(f"{'run':<5}{'first event':>12}{'first audio':>12}{'first action':>13}   what")
        for i in range(a.runs):
            task = TASKS[i % len(TASKS)]
            r = await one_turn(session, types, jpeg, task, a.timeout)
            what = "; ".join(r["calls"]) or f"no tool call, said: {r['said'][:60]!r}"
            print(f"{i:<5}{ms(r['first_event']):>12}{ms(r['first_audio']):>12}{ms(r['first_call']):>13}   {task} -> {what}")
            if i > 0 and r["first_call"] is not None:
                firsts.append(r["first_call"])
            await drain(session, 6.0)
        if firsts:
            firsts.sort()
            print(f"\nwarm runs: first action median {firsts[len(firsts) // 2] * 1e3:.0f} ms, worst {firsts[-1] * 1e3:.0f} ms, n={len(firsts)}")
            print("Compare: gpt-5.4-nano through the Vercel gateway had its first action ready in 1,030 to 1,306 ms.")
        else:
            print("\nNo warm run produced a tool call; check the model id and the tool declarations.")


if __name__ == "__main__":
    asyncio.run(main())

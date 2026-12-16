//! oxidive-probe: small benchmarks that check whether a Skydive-style loop
//! (live capture, act as generated, wait for settle, send only the change)
//! holds up on this machine. See README.md.
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde_json::{Value, json};

#[cfg(target_os = "linux")]
#[path = "platform_linux.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "platform_macos.rs"]
mod platform;
mod stream;
mod vision;

use platform::Desktop;

/// One screen picture, 4 bytes per pixel.
pub struct Frame {
    pub w: usize,
    pub h: usize,
    pub data: Vec<u8>,
    /// Byte order is B, G, R, x (X11); otherwise R, G, B, A.
    pub bgra: bool,
}

/// Must match `assets/target.html`.
const DELAYS: [u64; 10] = [60, 250, 800, 120, 450, 40, 1200, 300, 90, 600];
const ANIM: u64 = 180;

fn ms(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

pub fn report(name: &str, v: &mut Vec<f64>) {
    if v.is_empty() {
        return;
    }
    v.sort_by(|a, b| a.total_cmp(b));
    let p = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    let mean = v.iter().sum::<f64>() / v.len() as f64;
    println!("{name:<44} n={:<4} mean {mean:>8.2}  p50 {:>8.2}  p90 {:>8.2}  max {:>8.2}  (ms)", v.len(), p(0.5), p(0.9), p(1.0));
}

struct Args(Vec<String>);
impl Args {
    fn get<T: std::str::FromStr>(&self, key: &str, default: T) -> T {
        self.0.iter().position(|a| a == key).and_then(|i| self.0.get(i + 1)).and_then(|v| v.parse().ok()).unwrap_or(default)
    }
    fn has(&self, key: &str) -> bool {
        self.0.iter().any(|a| a == key)
    }
}

fn main() -> Result<()> {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let args = Args(argv.clone());
    match argv.first().map(String::as_str) {
        Some("capture") => capture(&args),
        Some("pipeline") => pipeline(&args),
        Some("loop") => act_loop(&args),
        Some("stream-sim") => stream_sim(&args),
        Some("model") => model(&args),
        Some("models") => models(&args),
        #[cfg(target_os = "macos")]
        Some("ax") => platform::ax_bench(args.get("--runs", 5), args.get("--limit", 5000)),
        _ => {
            println!("usage: oxidive-probe <capture|pipeline|loop|stream-sim|models|model|ax> [options]   (see README.md)");
            Ok(())
        }
    }
}

/// How fast can we take a full picture of the screen?
fn capture(args: &Args) -> Result<()> {
    let mut d = Desktop::open()?;
    let n: usize = args.get("--frames", 100);
    let first = d.grab()?;
    println!("backend: {}   screen: {}x{}", d.backend(), first.w, first.h);
    let mut t = Vec::new();
    let all = Instant::now();
    for _ in 0..n {
        let t0 = Instant::now();
        d.grab()?;
        t.push(ms(t0.elapsed()));
    }
    println!("{:.1} frames per second, back to back", n as f64 / all.elapsed().as_secs_f64());
    report("grab one full frame", &mut t);
    Ok(())
}

/// What does each client-side step cost per frame, and how many bytes go out?
fn pipeline(args: &Args) -> Result<()> {
    let synthetic = args.has("--synthetic");
    let (w, h): (usize, usize) = (args.get("--w", 2880), args.get("--h", 1800));
    let (a, mut b) = if synthetic {
        // A noisy but compressible picture, the size of a Retina display.
        let mk = || Frame { w, h, data: (0..w * h * 4).map(|i| ((i / 4 % w / 7) ^ (i / 4 / w / 5)) as u8).collect(), bgra: true };
        (mk(), mk())
    } else {
        let mut d = Desktop::open()?;
        (d.grab()?, d.grab()?)
    };
    println!("frame {}x{} ({})", a.w, a.h, if synthetic { "synthetic" } else { "live screen" });
    // Change a 400x120 region, about the size of a button plus its label.
    for y in 300..420.min(b.h) {
        for x in 500..900.min(b.w) {
            b.data[(y * b.w + x) * 4 + 1] ^= 0x5a;
        }
    }
    let runs = args.get("--runs", 30);
    let (mut same, mut diff, mut fp, mut full, mut crop) = (vec![], vec![], vec![], vec![], vec![]);
    let (mut full_bytes, mut crop_bytes, mut last, mut mad) = (0, 0, None, 0.0);
    for _ in 0..runs {
        let t = Instant::now();
        std::hint::black_box(vision::tile_diff(&a, &a));
        same.push(ms(t.elapsed()));
        let t = Instant::now();
        let d = vision::tile_diff(&a, &b);
        diff.push(ms(t.elapsed()));
        let t = Instant::now();
        mad = vision::fingerprint_mad(&vision::fingerprint(&a), &vision::fingerprint(&b));
        fp.push(ms(t.elapsed()) / 2.0);
        let t = Instant::now();
        full_bytes = vision::encode_jpeg(&b, None, 1024, 60)?.len();
        full.push(ms(t.elapsed()));
        let t = Instant::now();
        crop_bytes = vision::encode_jpeg(&b, d.bbox, 1024, 60)?.len();
        crop.push(ms(t.elapsed()));
        last = Some(d);
    }
    let d = last.context("no runs")?;
    println!("changed {} of {} tiles ({:.2}%), box {:?}", d.changed_tiles, d.total_tiles, d.fraction() * 100.0, d.bbox);
    report("tile diff, nothing changed", &mut same);
    report("tile diff, one region changed", &mut diff);
    report("48x30 fingerprint", &mut fp);
    println!("fingerprint difference for that region: {mad:.2} of 255 (open-skydive calls a screen still below 1.5)");
    report("full frame -> 1024 wide JPEG q60", &mut full);
    report("changed box only -> JPEG q60", &mut crop);
    println!("bytes to send: full frame {full_bytes}, changed box {crop_bytes} ({:.1}x smaller)", full_bytes as f64 / crop_bytes.max(1) as f64);
    Ok(())
}

struct Settled {
    /// From the action to the first changed frame.
    reaction: Option<Duration>,
    /// From the action to the moment we call the screen settled.
    total: Duration,
    frames: usize,
    /// Everything that differs between before and after.
    diff: vision::Diff,
    after: Frame,
}

/// How to decide the screen has answered an action.
#[derive(Clone, Copy)]
struct Policy {
    /// No change for this long means still.
    quiet: Duration,
    /// Give up after this long.
    timeout: Duration,
    /// Changes wholly within this many pixels of the click are feedback (a
    /// pressed button, a focus ring), not the answer. 0 turns this off.
    near: i32,
    /// With only feedback seen, keep waiting this long for a real answer.
    patience: Duration,
}

fn is_near(b: (usize, usize, usize, usize), at: (i32, i32), near: i32) -> bool {
    let (x0, y0, x1, y1) = (b.0 as i32, b.1 as i32, (b.0 + b.2) as i32, (b.1 + b.3) as i32);
    near > 0 && x0 >= at.0 - near && x1 <= at.0 + near && y0 >= at.1 - near && y1 <= at.1 + near
}

/// Wait for the screen to react to an action at `at`, then to stop changing.
fn wait_settled(d: &mut Desktop, before: &Frame, t0: Instant, at: (i32, i32), p: Policy) -> Result<Settled> {
    let mut prev = d.grab()?;
    let mut frames = 1;
    let first = vision::tile_diff(before, &prev);
    let mut reaction = first.bbox.map(|_| t0.elapsed());
    let mut answered = first.bbox.is_some_and(|b| !is_near(b, at, p.near));
    let mut last_change = Instant::now();
    loop {
        let cur = d.grab()?;
        frames += 1;
        let step = vision::tile_diff(&prev, &cur);
        if let Some(b) = step.bbox {
            if std::env::var_os("PROBE_TRACE").is_some() {
                println!("      +{:>5.0} ms  {:>3} tiles  box {:?}", ms(t0.elapsed()), step.changed_tiles, b);
            }
            reaction.get_or_insert_with(|| t0.elapsed());
            answered |= !is_near(b, at, p.near);
            last_change = Instant::now();
        }
        prev = cur;
        let still = last_change.elapsed() >= p.quiet;
        let settled = still && (answered || (reaction.is_some() && t0.elapsed() >= p.patience));
        if settled || t0.elapsed() >= p.timeout {
            let diff = vision::tile_diff(before, &prev);
            return Ok(Settled { reaction, total: t0.elapsed(), frames, diff, after: prev });
        }
    }
}

/// Act, wait for settle, diff: against the target page, whose true response
/// time for every step is known. Compares with a fixed sleep after each action.
fn act_loop(args: &Args) -> Result<()> {
    let mut d = Desktop::open()?;
    let steps: usize = args.get("--steps", 20);
    let policy = Policy {
        quiet: Duration::from_millis(args.get("--quiet", 120)),
        timeout: Duration::from_secs(4),
        near: args.get("--near", 0),
        patience: Duration::from_millis(args.get("--patience", 2000)),
    };
    let keys = args.has("--keys");
    let (x, y): (i32, i32) = (args.get("--x", 900), args.get("--y", 500));
    if keys {
        println!("Focus the browser window showing assets/target.html. Starting in 5 s...");
        std::thread::sleep(Duration::from_secs(5));
    }
    println!("backend: {}   quiet window: {} ms   ignore changes within {} px of the click", d.backend(), ms(policy.quiet), policy.near);
    println!("{:>4} {:>9} {:>7} {:>9} {:>9} {:>9} {:>7} {:>8} {:>9}", "step", "kind", "truth", "reaction", "settled", "overhead", "frames", "changed", "send");
    let (mut over, mut settle_total, mut truth_total, mut stale, mut early) = (vec![], 0.0, 0.0, [0usize; 3], 0usize);
    let sleeps = [300.0, 500.0, 1000.0];
    let (mut full_bytes, mut crop_bytes) = (0usize, 0usize);
    for i in 0..steps {
        let truth = (DELAYS[i % DELAYS.len()] + ANIM) as f64;
        let before = d.grab()?;
        let t0 = Instant::now();
        if keys { d.press_space()? } else { d.click(x, y)? }
        let s = wait_settled(&mut d, &before, t0, if keys { (-9999, -9999) } else { (x, y) }, policy)?;
        let kind = ["spinner", "silent", "feedback"][i % 3];
        if total_early(&s, truth) { early += 1; }
        let total = ms(s.total);
        let full = vision::encode_jpeg(&s.after, None, 1024, 60)?.len();
        let crop = s.diff.bbox.map(|b| vision::encode_jpeg(&s.after, Some(b), 1024, 60).map(|v| v.len())).transpose()?.unwrap_or(0);
        full_bytes += full;
        crop_bytes += crop;
        println!(
            "{i:>4} {kind:>9} {truth:>7.0} {:>9} {total:>9.0} {:>9.0} {:>7} {:>7.1}% {:>9}",
            s.reaction.map_or("none".into(), |r| format!("{:.0}", ms(r))),
            total - truth,
            s.frames,
            s.diff.fraction() * 100.0,
            format!("{}/{}", crop, full),
        );
        over.push(total - truth);
        settle_total += total;
        truth_total += truth;
        for (k, sl) in sleeps.iter().enumerate() {
            if *sl < truth {
                stale[k] += 1;
            }
        }
    }
    println!();
    report("overhead above the app's own time", &mut over);
    println!("app's own time, all steps: {truth_total:.0} ms    settle-based loop: {settle_total:.0} ms, and looks too early on {early} of {steps} steps");
    for (k, sl) in sleeps.iter().enumerate() {
        println!("fixed {sl:.0} ms sleep: {:.0} ms total, and looks too early on {} of {steps} steps", sl * steps as f64, stale[k]);
    }
    println!("bytes for the model, all steps: changed boxes {crop_bytes} vs full frames {full_bytes} ({:.1}x smaller)", full_bytes as f64 / crop_bytes.max(1) as f64);
    Ok(())
}

/// Settled before the app had finished (20 ms of slack for timer jitter).
fn total_early(s: &Settled, truth: f64) -> bool {
    ms(s.total) + 20.0 < truth
}

fn post_stream(base: &str, key: Option<&str>, body: &Value, agent: &ureq::Agent) -> Result<stream::Timeline> {
    let t0 = Instant::now();
    let mut req = agent.post(&format!("{base}/chat/completions"));
    if let Some(k) = key {
        req = req.header("authorization", &format!("Bearer {k}"));
    }
    let resp = req.send_json(body).context("request failed")?;
    let headers = t0.elapsed();
    stream::read_stream(resp.into_body().into_reader(), t0, headers)
}

/// Local stand-in model: how much sooner do actions start when each tool call
/// runs as its arguments complete, instead of after the whole reply?
fn stream_sim(args: &Args) -> Result<()> {
    let calls: usize = args.get("--calls", 4);
    let ttft = Duration::from_millis(args.get("--ttft", 400));
    let tps: f64 = args.get("--tokens-per-sec", 120.0);
    let base = stream::mock_server(calls, ttft, Duration::from_secs_f64(1.0 / tps))?;
    let agent = ureq::Agent::new_with_defaults();
    let tl = post_stream(&base, None, &json!({"stream": true}), &agent)?;
    println!("mock model: first token {} ms, {tps} tokens/s, {calls} tool calls in one reply", ms(ttft));
    for (t, c) in &tl.calls {
        println!("  call {} ready at {:>6.0} ms   (waiting for the whole reply: {:.0} ms)", c.index, ms(*t), ms(tl.end));
    }
    let first = tl.calls.first().map(|c| ms(c.0)).unwrap_or(0.0);
    println!("first action starts {:.0} ms sooner ({:.1}x)", ms(tl.end) - first, ms(tl.end) / first.max(1.0));
    Ok(())
}

fn tools() -> Value {
    let f = |name: &str, desc: &str, props: Value, req: &[&str]| json!({"type": "function", "function": {"name": name, "description": desc, "parameters": {"type": "object", "properties": props, "required": req}}});
    json!([
        f("click", "Click at a point on the screenshot, in pixels of the image as sent.", json!({"x": {"type": "integer"}, "y": {"type": "integer"}, "label": {"type": "string", "description": "What is being clicked"}}), &["x", "y", "label"]),
        f("type_text", "Type text into the focused field.", json!({"text": {"type": "string"}}), &["text"]),
        f("key", "Press a key or chord, such as cmd+s.", json!({"combo": {"type": "string"}}), &["combo"]),
        f("done", "The task is complete.", json!({"summary": {"type": "string"}}), &["summary"]),
    ])
}

/// List the endpoint's model ids, optionally only those containing `--filter`.
fn models(args: &Args) -> Result<()> {
    let base: String = args.get("--base", "https://ai-gateway.vercel.sh/v1".to_string());
    let filter: String = args.get("--filter", String::new());
    let v: Value = ureq::get(&format!("{base}/models")).call()?.into_body().read_json()?;
    for m in v["data"].as_array().context("no data array")? {
        let id = m["id"].as_str().unwrap_or("");
        if filter.split(',').any(|f| id.contains(f)) {
            println!("{id}");
        }
    }
    Ok(())
}

/// Real model, through an OpenAI-compatible endpoint (Vercel AI Gateway by
/// default): screenshot in, streamed tool calls out, timed.
fn model(args: &Args) -> Result<()> {
    let base: String = args.get("--base", "https://ai-gateway.vercel.sh/v1".to_string());
    let key_env: String = args.get("--key-env", "AI_GATEWAY_API_KEY".to_string());
    let Ok(key) = std::env::var(&key_env) else { bail!("set {key_env} first") };
    let models: String = args.get("--models", String::new());
    if models.is_empty() {
        bail!("pass --models a,b,c (list them with: oxidive-probe models --filter flash,mini,haiku)");
    }
    let runs: usize = args.get("--runs", 4);
    let width: usize = args.get("--width", 1024);
    let task: String = args.get("--task", "Open the Apple menu, then open System Settings. Emit every action you can already see is needed, in order, as separate tool calls.".to_string());
    let frame = match args.get("--image", String::new()) {
        p if !p.is_empty() => std::fs::read(p)?,
        _ => {
            let mut d = Desktop::open()?;
            let t = Instant::now();
            let f = d.grab()?;
            let jpg = vision::encode_jpeg(&f, None, width, 60)?;
            println!("screenshot {}x{} -> {} bytes JPEG, grab+encode {:.0} ms", f.w, f.h, jpg.len(), ms(t.elapsed()));
            jpg
        }
    };
    let url = format!("data:image/jpeg;base64,{}", base64::engine::general_purpose::STANDARD.encode(&frame));
    let agent = ureq::Agent::new_with_defaults();
    for m in models.split(',') {
        println!("\n== {m}");
        let body = json!({
            "model": m, "stream": true, "stream_options": {"include_usage": true}, "tools": tools(), "tool_choice": "required", "max_tokens": 400,
            "messages": [
                {"role": "system", "content": "You control a computer. Act only through the tools. Do not explain."},
                {"role": "user", "content": [{"type": "text", "text": task}, {"type": "image_url", "image_url": {"url": url}}]},
            ],
        });
        let (mut head, mut first, mut call1, mut end) = (vec![], vec![], vec![], vec![]);
        for r in 0..runs {
            match post_stream(&base, Some(&key), &body, &agent) {
                Ok(tl) => {
                    let c1 = tl.calls.first().map(|c| ms(c.0));
                    println!(
                        "  run {r}{}: headers {:.0}  first delta {}  first action ready {}  reply done {:.0} ms   {} calls: {}   usage {}",
                        if r == 0 { " (cold connection)" } else { "" },
                        ms(tl.headers),
                        tl.first_delta.map_or("-".into(), |d| format!("{:.0}", ms(d))),
                        c1.map_or("-".into(), |d| format!("{d:.0}")),
                        ms(tl.end),
                        tl.calls.len(),
                        tl.calls.iter().map(|(t, c)| format!("{}@{:.0}", c.name, ms(*t))).collect::<Vec<_>>().join(" "),
                        tl.usage,
                    );
                    if r > 0 {
                        head.push(ms(tl.headers));
                        first.extend(tl.first_delta.map(ms));
                        call1.extend(c1);
                        end.push(ms(tl.end));
                    }
                }
                Err(e) => println!("  run {r}: failed: {e:#}"),
            }
        }
        report("  warm: response headers", &mut head);
        report("  warm: first streamed delta", &mut first);
        report("  warm: first action ready to run", &mut call1);
        report("  warm: whole reply", &mut end);
    }
    Ok(())
}

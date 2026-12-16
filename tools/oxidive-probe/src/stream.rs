//! Act while the model is still writing: pull tool calls out of an OpenAI
//! style `chat.completions` SSE stream the moment each one's JSON closes.
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::Value;

#[derive(Debug, Clone, PartialEq)]
pub struct Call {
    pub index: u64,
    pub name: String,
    pub args: Value,
}

#[derive(Default)]
struct Partial {
    name: String,
    args: String,
    /// Bytes of `args` already scanned, and the scanner's state there.
    scanned: usize,
    depth: i32,
    in_str: bool,
    esc: bool,
    done: bool,
}

impl Partial {
    /// True once the arguments form one complete JSON object.
    fn feed(&mut self, more: &str) -> bool {
        self.args.push_str(more);
        for &c in &self.args.as_bytes()[self.scanned..] {
            if self.in_str {
                match (self.esc, c) {
                    (true, _) => self.esc = false,
                    (false, b'\\') => self.esc = true,
                    (false, b'"') => self.in_str = false,
                    _ => {}
                }
            } else {
                match c {
                    b'"' => self.in_str = true,
                    b'{' | b'[' => self.depth += 1,
                    b'}' | b']' => self.depth -= 1,
                    _ => {}
                }
            }
        }
        self.scanned = self.args.len();
        self.depth == 0 && !self.in_str && self.args.trim_start().starts_with('{')
    }
}

/// Feed it each SSE `data:` payload; it returns the calls that just completed.
#[derive(Default)]
pub struct Assembler {
    parts: Vec<Partial>,
}

impl Assembler {
    pub fn push(&mut self, chunk: &Value) -> Vec<Call> {
        let mut out = Vec::new();
        let Some(deltas) = chunk["choices"][0]["delta"]["tool_calls"].as_array() else { return out };
        for d in deltas {
            let index = d["index"].as_u64().unwrap_or(0);
            while self.parts.len() <= index as usize {
                self.parts.push(Partial::default());
            }
            let p = &mut self.parts[index as usize];
            if let Some(n) = d["function"]["name"].as_str() {
                p.name.push_str(n);
            }
            let more = d["function"]["arguments"].as_str().unwrap_or("");
            if !p.done && !more.is_empty() && p.feed(more) {
                if let Ok(args) = serde_json::from_str(&p.args) {
                    p.done = true;
                    out.push(Call { index, name: p.name.clone(), args });
                }
            }
        }
        out
    }
}

/// Timings of one streamed reply, all measured from the moment the request was sent.
#[derive(Debug, Default)]
pub struct Timeline {
    pub headers: Duration,
    pub first_delta: Option<Duration>,
    pub calls: Vec<(Duration, Call)>,
    pub end: Duration,
    pub text: String,
    pub usage: Value,
}

/// Read an SSE body to its end, timing each completed tool call.
pub fn read_stream(body: impl Read, t0: Instant, headers: Duration) -> Result<Timeline> {
    let mut tl = Timeline { headers, ..Default::default() };
    let mut asm = Assembler::default();
    for line in BufReader::new(body).lines() {
        let line = line?;
        let Some(data) = line.strip_prefix("data:") else { continue };
        let data = data.trim();
        if data == "[DONE]" {
            break;
        }
        let Ok(v) = serde_json::from_str::<Value>(data) else { continue };
        let delta = &v["choices"][0]["delta"];
        if tl.first_delta.is_none() && (delta["tool_calls"].is_array() || delta["content"].as_str().is_some_and(|s| !s.is_empty())) {
            tl.first_delta = Some(t0.elapsed());
        }
        if let Some(s) = delta["content"].as_str() {
            tl.text.push_str(s);
        }
        if v["usage"].is_object() {
            tl.usage = v["usage"].clone();
        }
        for c in asm.push(&v) {
            tl.calls.push((t0.elapsed(), c));
        }
    }
    tl.end = t0.elapsed();
    Ok(tl)
}

/// A local stand-in for a model: answers any POST with `calls` tool calls,
/// the first token after `ttft`, then one token every `per_token`.
pub fn mock_server(calls: usize, ttft: Duration, per_token: Duration) -> Result<String> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            // Read the request head and body (small), then answer.
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut l = String::new();
                if r.read_line(&mut l).unwrap_or(0) == 0 || l == "\r\n" {
                    break;
                }
                if let Some(v) = l.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap_or(0);
                }
            }
            let mut body = vec![0u8; len];
            let _ = r.read_exact(&mut body);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n");
            let _ = s.flush();
            std::thread::sleep(ttft);
            let send = |s: &mut std::net::TcpStream, delta: Value| {
                let chunk = serde_json::json!({"choices": [{"index": 0, "delta": delta}]});
                let _ = s.write_all(format!("data: {chunk}\n\n").as_bytes());
                let _ = s.flush();
                std::thread::sleep(per_token);
            };
            for i in 0..calls {
                send(&mut s, serde_json::json!({"tool_calls": [{"index": i, "id": format!("call_{i}"), "type": "function", "function": {"name": "click", "arguments": ""}}]}));
                // About 14 tokens of arguments, the size of a click with a label.
                let args = format!("{{\"x\": {}, \"y\": {}, \"label\": \"Save {{draft}} \\\"now\\\"\"}}", 100 + i * 40, 200 + i * 10);
                let bytes: Vec<char> = args.chars().collect();
                for piece in bytes.chunks(4) {
                    let piece: String = piece.iter().collect();
                    send(&mut s, serde_json::json!({"tool_calls": [{"index": i, "function": {"arguments": piece}}]}));
                }
            }
            let _ = s.write_all(b"data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\ndata: [DONE]\n\n");
        }
    });
    Ok(format!("http://{addr}/v1"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn chunk(index: u64, name: Option<&str>, args: &str) -> Value {
        let mut f = json!({"arguments": args});
        if let Some(n) = name {
            f["name"] = json!(n);
        }
        json!({"choices": [{"delta": {"tool_calls": [{"index": index, "function": f}]}}]})
    }

    #[test]
    fn a_call_completes_on_its_closing_brace_not_at_stream_end() {
        let mut a = Assembler::default();
        assert!(a.push(&chunk(0, Some("click"), "")).is_empty());
        assert!(a.push(&chunk(0, None, "{\"x\": 1")).is_empty());
        let done = a.push(&chunk(0, None, "0, \"y\": 2}"));
        assert_eq!(done, vec![Call { index: 0, name: "click".into(), args: json!({"x": 10, "y": 2}) }]);
        // Nothing fires twice.
        assert!(a.push(&chunk(1, Some("type"), "{\"t")).is_empty());
    }

    #[test]
    fn braces_and_quotes_inside_strings_do_not_close_a_call() {
        let mut a = Assembler::default();
        assert!(a.push(&chunk(0, Some("type"), "{\"text\": \"a } b \\\" {")).is_empty());
        assert!(a.push(&chunk(0, None, " c\", \"n\": {\"k\": [1, 2]")).is_empty());
        let done = a.push(&chunk(0, None, "}}"));
        assert_eq!(done[0].args, json!({"text": "a } b \" { c", "n": {"k": [1, 2]}}));
    }

    #[test]
    fn an_escape_split_across_chunks_is_still_an_escape() {
        let mut a = Assembler::default();
        assert!(a.push(&chunk(0, Some("type"), "{\"text\": \"x\\")).is_empty());
        assert!(a.push(&chunk(0, None, "\"}")).is_empty()); // the quote was escaped: still inside the string
        assert_eq!(a.push(&chunk(0, None, "\"}"))[0].args, json!({"text": "x\"}"}));
    }

    #[test]
    fn interleaved_calls_complete_independently() {
        let mut a = Assembler::default();
        a.push(&chunk(0, Some("click"), "{\"x\":"));
        a.push(&chunk(1, Some("key"), "{\"k\":"));
        assert_eq!(a.push(&chunk(1, None, "\"a\"}"))[0].name, "key");
        assert_eq!(a.push(&chunk(0, None, "1}"))[0].name, "click");
    }

    #[test]
    fn the_mock_stream_yields_calls_before_it_ends() {
        let base = mock_server(3, Duration::from_millis(20), Duration::from_millis(2)).unwrap();
        let t0 = Instant::now();
        let resp = ureq::post(&format!("{base}/chat/completions")).send_json(json!({"stream": true})).unwrap();
        let tl = read_stream(resp.into_body().into_reader(), t0, t0.elapsed()).unwrap();
        assert_eq!(tl.calls.len(), 3);
        assert_eq!(tl.calls[0].1.args["label"], "Save {draft} \"now\"");
        assert!(tl.calls[0].0 < tl.end.mul_f32(0.6), "first call at {:?} of {:?}", tl.calls[0].0, tl.end);
    }
}

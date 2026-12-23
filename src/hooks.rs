//! Optional programs a profile names in `[hooks]`. The gate runs before a turn and decides whether
//! the model is called at all; the check runs after a run, before anything it wrote is logged, and
//! accepts its reply, rejects it for another try, or replaces it.
//!
//! Each is run as `PROGRAM PROFILE_DIR` with one JSON object on standard input and must print one
//! JSON object on standard output and exit 0. Anything else (a crash, a timeout, output that does
//! not parse) counts as a failed hook, which leaves the turn silent. Every decision, and every draft
//! the check does not let through, goes to `hooks.jsonl`, which no prompt includes.

use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::log::Kind;
use crate::util::now_iso;
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

/// A log entry a checked turn would have written.
#[derive(Debug, Clone)]
pub struct Held {
    pub kind: Kind,
    pub text: String,
    pub run: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum Verdict {
    Accept,
    Reject(String),
    Replace(String),
}

/// The reply in what a run would log: its agent texts, as the chat would show them.
pub fn draft(held: &[Held]) -> String {
    held.iter().filter(|h| h.kind == Kind::Agent).map(|h| h.text.as_str()).collect::<Vec<_>>().join("\n\n")
}

/// The last `n` whole messages before log index `end`, oldest first.
fn recent(engine: &Engine, end: u64, n: usize) -> Result<Vec<Value>> {
    let mut m = engine.mem();
    let (mut start, mut count) = (end, 0);
    while start > 0 {
        if !m.log.get(start - 1)?.more {
            if count == n {
                break;
            }
            count += 1;
        }
        start -= 1;
    }
    let (mut out, mut text, mut first) = (Vec::new(), String::new(), None);
    for k in start..end {
        let r = m.log.get(k)?;
        let (i, kind, date) = first.get_or_insert((r.i, r.kind, r.date.clone())).clone();
        text.push_str(&r.text);
        if !r.more {
            out.push(json!({"i": i, "kind": kind.as_str(), "text": std::mem::take(&mut text), "date": date}));
            first = None;
        }
    }
    Ok(out)
}

fn messages(batch: &[(String, Option<String>)]) -> Value {
    batch.iter().map(|(text, date)| json!({"text": text, "date": date})).collect()
}

async fn call(engine: &Engine, program: &Path, input: &Value) -> Result<Value> {
    let fail = |e: String| Error::Msg(format!("hook {}: {e}", program.display()));
    let mut child = tokio::process::Command::new(program)
        .arg(&engine.dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| fail(format!("cannot run: {e}")))?;
    let mut stdin = child.stdin.take().expect("stdin is piped");
    let body = input.to_string();
    let run = async move {
        // A program that exits without reading its input is judged by its output alone.
        let _ = stdin.write_all(body.as_bytes()).await;
        drop(stdin);
        child.wait_with_output().await
    };
    let out = tokio::time::timeout(Duration::from_secs(engine.cfg.hooks.timeout), run)
        .await
        .map_err(|_| fail(format!("timed out after {}s", engine.cfg.hooks.timeout)))?
        .map_err(|e| fail(e.to_string()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(fail(format!("{}: {}", out.status, err.trim().chars().take(600).collect::<String>())));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| fail(format!("output is not one JSON object: {e}")))
}

pub fn record(engine: &Engine, mut entry: Value) {
    entry["date"] = now_iso().into();
    let line = entry.to_string() + "\n";
    let written = std::fs::OpenOptions::new().create(true).append(true).open(engine.dir.join("hooks.jsonl")).and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
    if let Err(e) = written {
        eprintln!("endchat: cannot write hooks.jsonl: {e}");
    }
}

/// Whether the model should be called for `batch`, the messages about to start a turn, and the
/// gate's reason. Input: `{"hook": "gate", "messages": [{text, date}], "history": [{i, kind, text, date}]}`.
/// Output: `{"call": true|false, "reason": "..."}`, the reason optional.
pub async fn gate(engine: &Engine, program: &Path, batch: &[(String, Option<String>)]) -> Result<(bool, Option<String>)> {
    let end = engine.mem().log.len();
    let input = json!({"hook": "gate", "messages": messages(batch), "history": recent(engine, end, engine.cfg.hooks.history)?});
    let out = call(engine, program, &input).await?;
    let reason = out.get("reason").and_then(Value::as_str).map(str::to_owned);
    match out.get("call").and_then(Value::as_bool) {
        Some(call) => Ok((call, reason)),
        None => Err(Error::Msg(format!("hook {}: output has no boolean \"call\": {out}", program.display()))),
    }
}

/// The check's verdict on `draft`. The history ends with the messages that started the turn.
/// Input: `{"hook": "check", "draft": "...", "try": N, "tries": MAX, "messages": [{text, date}], "history": [...]}`.
/// Output: `{"verdict": "accept"}`, `{"verdict": "reject", "reason": "..."}` or
/// `{"verdict": "replace", "text": "..."}` with non-empty text.
pub async fn check(engine: &Engine, program: &Path, draft: &str, attempt: usize, batch: &[(String, Option<String>)]) -> Result<Verdict> {
    let end = engine.mem().log.len();
    let input = json!({
        "hook": "check", "draft": draft, "try": attempt, "tries": engine.cfg.hooks.tries,
        "messages": messages(batch), "history": recent(engine, end, engine.cfg.hooks.history)?,
    });
    let out = call(engine, program, &input).await?;
    let text = |k: &str| out.get(k).and_then(Value::as_str).map(str::to_owned);
    match out.get("verdict").and_then(Value::as_str) {
        Some("accept") => Ok(Verdict::Accept),
        Some("reject") => Ok(Verdict::Reject(text("reason").unwrap_or_default())),
        Some("replace") => match text("text") {
            Some(t) if !t.trim().is_empty() => Ok(Verdict::Replace(t)),
            _ => Err(Error::Msg(format!("hook {}: a replace verdict needs non-empty \"text\": {out}", program.display()))),
        },
        _ => Err(Error::Msg(format!("hook {}: output has no verdict of accept, reject or replace: {out}", program.display()))),
    }
}

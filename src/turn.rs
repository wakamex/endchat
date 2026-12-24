//! A turn: one user message, one fresh AOP run over the view, and a short loop of tool rounds.
//!
//! AOP cannot yet relay a tool server into a run, so `zoom` and `date` are called as text: the
//! model writes the call alone on a line, endchat answers it and continues the same run with
//! `aop resume`. Nothing else carries over between turns.

use crate::aop::{AopResult, RunArgs};
use crate::compact::Call;
use crate::engine::Engine;
use crate::error::{Result, msg};
use crate::hooks::{Held, Verdict};
use serde_json::json;
use crate::events::{Event, parse_claude};
use crate::log::Kind;
use crate::util::now_iso;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

/// How long a turn waits for earlier messages to be summarized before it goes on with placeholders.
const SUMMARY_WAIT: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnEvent {
    Queued,
    /// The message is logged as message `i`.
    Accepted(u64),
    Agent(String),
    Tool(String),
    Echo(String),
    Error(String),
    Done,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolCall {
    Zoom { id: u64, n: u64, offset: usize },
    Date { id: u64 },
    /// A configured command and its argument text.
    Ext { name: String, arg: String },
}

impl ToolCall {
    pub fn log_text(&self) -> String {
        match self {
            ToolCall::Zoom { id, n, offset: 0 } => format!("zoom {{\"id\":{id},\"n\":{n}}}"),
            ToolCall::Zoom { id, n, offset } => format!("zoom {{\"id\":{id},\"n\":{n},\"offset\":{offset}}}"),
            ToolCall::Date { id } => format!("date {{\"id\":{id}}}"),
            ToolCall::Ext { name, arg } => format!("{name} {}", serde_json::Value::from(arg.as_str())),
        }
    }

    pub fn label(&self) -> String {
        match self {
            ToolCall::Zoom { id, n, offset: 0 } => format!("zoom({id}, {n})"),
            ToolCall::Zoom { id, n, offset } => format!("zoom({id}, {n}, {offset})"),
            ToolCall::Date { id } => format!("date({id})"),
            ToolCall::Ext { name, arg } => format!("{name} {arg}"),
        }
    }
}

/// Stands for a line break inside a command's argument, so that every call is one line. It is a private-use character.
const BREAK: &str = "\u{E000}";

/// A line that is exactly one call, optionally in backticks.
fn parse_line(line: &str, cmds: &[String]) -> Option<ToolCall> {
    let t = line.trim().trim_matches('`').trim();
    for name in cmds {
        let Some(rest) = t.strip_prefix(name.as_str()) else { continue };
        let arg = match rest.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
            Some(inner) => inner,
            None if rest.starts_with(' ') => rest,
            None => continue,
        };
        return Some(ToolCall::Ext { name: name.clone(), arg: arg.trim().replace(BREAK, "\n") });
    }
    let (name, rest) = t.split_once('(')?;
    let args: Vec<u64> = rest.strip_suffix(')')?.split(',').map(|a| a.trim().parse().ok()).collect::<Option<_>>()?;
    match (name, args.as_slice()) {
        ("zoom", [id, n]) => Some(ToolCall::Zoom { id: *id, n: *n, offset: 0 }),
        ("zoom", [id, n, off]) => Some(ToolCall::Zoom { id: *id, n: *n, offset: *off as usize }),
        ("date", [id]) => Some(ToolCall::Date { id: *id }),
        _ => None,
    }
}

/// The reply with XML-style calls (`<invoke name="zoom"><parameter name="id">3</parameter>...`) rewritten
/// as call lines, which some replies use instead of the prompt's syntax, and a command whose argument runs over
/// several lines joined into one.
fn normalize(text: &str, cmds: &[String]) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find("<invoke name=\"") {
        out += &rest[..at];
        let from = &rest[at + "<invoke name=\"".len()..];
        let name = from.split('"').next().unwrap_or("");
        let end = from.find("</invoke>").map(|e| e + "</invoke>".len()).or_else(|| from.find("<invoke ")).unwrap_or(from.len());
        let (body, after) = from.split_at(end);
        let mut args: Vec<(&str, &str)> = Vec::new();
        let mut p = body;
        while let Some(i) = p.find("<parameter name=\"") {
            p = &p[i + "<parameter name=\"".len()..];
            let Some((key, tail)) = p.split_once("\">") else { break };
            let value = tail.split("</parameter>").next().unwrap_or("").trim();
            args.push((key, value));
        }
        let arg = |k: &str| args.iter().find(|(a, _)| *a == k).map(|(_, v)| *v);
        match (name, arg("id")) {
            ("zoom", Some(id)) => {
                out += &format!("\nzoom({id}, {}{})\n", arg("n").unwrap_or("1"), arg("offset").map_or(String::new(), |o| format!(", {o}")));
            }
            ("date", Some(id)) => out += &format!("\ndate({id})\n"),
            (n, _) if cmds.iter().any(|c| c == n) => {
                out += &format!("\n{n}({})\n", args.iter().map(|(_, v)| v.replace('\n', BREAK)).collect::<Vec<_>>().join(" "));
            }
            _ => out += "\n<invoke>\n",
        }
        rest = after;
    }
    join_long_call(out + rest, cmds)
}

/// A command call whose first line leaves a bracket open takes in the rest of the reply, joined into one line, since
/// only the reply's end tells which closing bracket is the call's. It is a call when the reply ends with `)` and no
/// later line starts another call. Otherwise the joined line ends in a break, which no call does, so all of it is one
/// broken call, which the model is asked to write again, and none of it is kept as the reply.
fn join_long_call(text: String, cmds: &[String]) -> String {
    let mut from = 0;
    for line in text.split_inclusive('\n') {
        if starts_call(line, cmds) && line.matches('(').count() > line.matches(')').count() {
            let start = from + line.len() - line.trim_start().trim_start_matches('`').len();
            let end = text.trim_end().trim_end_matches('`').trim_end();
            let closed = end.ends_with(')') && !text[from + line.len()..].lines().any(|l| starts_call(l, cmds));
            let call = end.get(start..).unwrap_or_default().replace('\n', BREAK);
            return format!("{}{call}{}", &text[..from], if closed { "" } else { BREAK });
        }
        from += line.len();
    }
    text
}

fn starts_call(line: &str, cmds: &[String]) -> bool {
    let t = line.trim_start().trim_start_matches('`');
    cmds.iter().any(|name| t.strip_prefix(name.as_str()).is_some_and(|rest| rest.starts_with('(')))
}

pub fn parse_calls(text: &str, cmds: &[String]) -> Vec<ToolCall> {
    normalize(text, cmds).lines().filter_map(|l| parse_line(l, cmds)).collect()
}

/// A leftover tool-call fragment that parsed to nothing.
fn is_fragment(line: &str, cmds: &[String]) -> bool {
    let t = line.trim_start();
    t.starts_with("<invoke") || t.starts_with("</invoke") || t.starts_with("<parameter") || (starts_call(line, cmds) && parse_line(line, cmds).is_none())
}

/// The reply has a tool call that could not be read.
pub fn has_broken_call(text: &str, cmds: &[String]) -> bool {
    normalize(text, cmds).lines().any(|l| is_fragment(l, cmds))
}

/// The reply without its call lines.
pub fn strip_calls(text: &str, cmds: &[String]) -> String {
    normalize(text, cmds).lines().filter(|l| parse_line(l, cmds).is_none() && !is_fragment(l, cmds)).collect::<Vec<_>>().join("\n").trim().to_owned()
}

/// Repeated with every message, where the model is least likely to skip it.
const TAIL_NOTE: &str = "note: the view lines are summaries. Zoom to the original messages before you answer anything about the chat, and do not answer from the lines alone.";

const BROKEN_CALL: &str = "Your last reply held a tool call that could not be read. Write each call alone on a line, in the form the system prompt shows; a call whose argument runs over several lines must close its bracket at the very end of the reply. Then answer the user once you have what you need.\n";

fn cmds(engine: &Engine) -> Vec<String> {
    engine.cfg.turn.commands.keys().cloned().collect()
}

fn emit(tx: &UnboundedSender<TurnEvent>, e: TurnEvent) {
    let _ = tx.send(e);
}

/// Accept a user message. If a turn is running it is queued; otherwise a turn starts. When a turn
/// ends, every message queued while it ran goes into one next turn together, in order, whether or
/// not the turn before succeeded. Returns the first turn's error.
pub async fn say(engine: Arc<Engine>, text: String, date: Option<String>, tx: UnboundedSender<TurnEvent>) -> Result<()> {
    {
        // The flag is read and cleared under the inbox lock, so a queued message always has a turn to take it.
        let mut inbox = engine.inbox.lock().expect("inbox lock poisoned");
        if engine.turn_running.swap(true, Ordering::SeqCst) {
            inbox.push_back((text, date));
            drop(inbox);
            engine.set_activity(|_| {});
            emit(&tx, TurnEvent::Queued);
            emit(&tx, TurnEvent::Done);
            return Ok(());
        }
    }
    let mut batch = vec![(text, date)];
    let mut outcome = Ok(());
    while !batch.is_empty() {
        let r = run_turn(&engine, &batch, &tx).await;
        discard_held(&engine);
        engine.turn_ended(matches!(r, Ok(Ended::Done)));
        if let Ok(Ended::HookFailed(e)) = &r {
            // Silent: a failed hook leaves no note, since the chat would read it as part of its own turn.
            eprintln!("endchat: {e}; the turn stays silent");
            engine.set_error(format!("turn silent: {e}"));
            emit(&tx, TurnEvent::Error(e.clone()));
        }
        if let Err(e) = r {
            // The next turn sees this turn's steps with no reply; the note says why.
            let why = e.to_string();
            let how = if why.contains("(timed out)") { "timed out" } else { "failed" };
            let note = format!("[endchat] the turn for the message above {how} before it finished: {}", why.chars().take(600).collect::<String>());
            if let Err(err) = engine.append(Kind::Note, &note, None) {
                eprintln!("endchat: cannot note the failed turn: {err}");
            }
            engine.set_error(format!("turn failed: {e}"));
            emit(&tx, TurnEvent::Error(e.to_string()));
            if outcome.is_ok() {
                outcome = Err(e);
            }
        }
        let mut inbox = engine.inbox.lock().expect("inbox lock poisoned");
        batch = inbox.drain(..).collect();
        if batch.is_empty() {
            engine.turn_running.store(false, Ordering::SeqCst);
        }
    }
    engine.set_activity(|a| *a = crate::engine::Activity::default());
    emit(&tx, TurnEvent::Done);
    outcome
}

async fn wait_for_summaries(engine: &Engine) {
    let mut rx = engine.subscribe();
    let deadline = tokio::time::Instant::now() + SUMMARY_WAIT;
    loop {
        {
            let m = engine.mem();
            if m.turn_may_proceed(m.log.len()) {
                return;
            }
        }
        if tokio::time::timeout_at(deadline, rx.changed()).await.is_err() {
            eprintln!("endchat: turn goes on with unsummarized messages after {SUMMARY_WAIT:?}");
            return;
        }
    }
}

fn write_prompt(engine: &Engine, text: &str) -> Result<PathBuf> {
    let path = engine.scratch.join(format!("turn-{}-{}.txt", std::process::id(), now_iso().replace([':', '-'], "")));
    std::fs::write(&path, text)?;
    Ok(path)
}

fn run_args(engine: &Engine, prompt_file: PathBuf, parts: bool, label: u64, effort: &str) -> RunArgs {
    let t = &engine.cfg.turn;
    RunArgs {
        agent: t.agent.clone(),
        model: t.model.clone(),
        effort: effort.to_owned(),
        profile: t.profile.clone(),
        no_web: t.no_web,
        tools: (!t.native).then(|| t.tools.clone()),
        system_prompt_file: (!t.native).then(|| engine.system_file.clone()),
        prompt_file,
        parts,
        timeout: t.timeout,
        task: (t.profile != "sealed" && !t.native).then(|| t.task.clone().unwrap_or_else(|| format!("endchat-turn-{label}"))),
        workdir: if t.native { t.workdir.clone() } else { None },
        native_state: t.native,
        claude_settings: claude_settings(t),
        uncached: false,
    }
}

/// Built into Claude Code and switched on per session by a remote flag, so its line in the system
/// prompt comes and goes between sessions, and a native turn whose line differs from the previous
/// turn's writes its whole history to the prompt cache again.
const FLAGGED_PLUGIN: &str = "cc-plugin-easel@builtin";

/// The Claude Code settings for a turn: the profile's `claude_settings`, and for a native Claude turn
/// the flagged plugin turned off unless the profile says otherwise.
fn claude_settings(t: &crate::profile::Turn) -> Option<String> {
    let mut s = t.claude_settings.clone();
    if t.native && t.agent == "claude" {
        let obj = s.get_or_insert_with(|| serde_json::json!({}));
        let plugins = obj.as_object_mut().expect("checked at load").entry("enabledPlugins").or_insert_with(|| serde_json::json!({}));
        if let Some(p) = plugins.as_object_mut() {
            p.entry(FLAGGED_PLUGIN).or_insert(serde_json::Value::Bool(false));
        }
    }
    s.map(|s| s.to_string())
}

fn turn_aop(engine: &Engine) -> crate::aop::Aop {
    let t = &engine.cfg.turn;
    // A native run gets its working directory as `--workdir`, and its records stay in the profile.
    let cwd = if t.profile == "sealed" || t.native { engine.dir.clone() } else { t.workdir.clone().unwrap_or_else(|| engine.dir.clone()) };
    crate::aop::Aop { bin: engine.cfg.aop_bin.clone(), cwd }
}

fn log(engine: &Engine, tx: &UnboundedSender<TurnEvent>, kind: Kind, text: &str, run: &str) -> Result<()> {
    if let Some(held) = engine.hold.lock().expect("hold lock poisoned").as_mut() {
        held.push(Held { kind, text: text.to_owned(), run: run.to_owned() });
        return Ok(());
    }
    engine.append(kind, text, Some(run))?;
    emit(
        tx,
        match kind {
            Kind::Agent => TurnEvent::Agent(text.to_owned()),
            Kind::Tool => TurnEvent::Tool(text.to_owned()),
            _ => TurnEvent::Echo(text.to_owned()),
        },
    );
    Ok(())
}

/// Log what a run did, in order, and watch the units its tools started. Returns the calls the model
/// made as text, taken from its final message.
/// Log the events of a finished run after the first `skip`, which were logged while it ran.
fn log_run(engine: &Arc<Engine>, tx: &UnboundedSender<TurnEvent>, aop: &crate::aop::Aop, r: &AopResult, skip: usize) -> Result<Vec<ToolCall>> {
    let all = std::fs::read_to_string(aop.events_path(&r.run_id)).map(|s| parse_claude(&s)).unwrap_or_default();
    let none = all.is_empty();
    let mut events: Vec<Event> = all.into_iter().skip(skip).collect();
    // The text of a refused run is the harness's error, not a reply.
    let refused = !r.succeeded && r.refusal.is_some();
    if refused {
        events.retain(|e| !matches!(e, Event::Text(_)));
    }
    if none && !refused {
        eprintln!("endchat: no readable events for run {}; logging its final message only", r.run_id);
        let text = strip_calls(r.reply(), &cmds(engine));
        if !text.is_empty() {
            log(engine, tx, Kind::Agent, &text, &r.run_id)?;
        }
    }
    for e in events {
        log_event(engine, tx, e, &r.run_id)?;
    }
    Ok(parse_calls(r.reply(), &cmds(engine)))
}

fn log_event(engine: &Arc<Engine>, tx: &UnboundedSender<TurnEvent>, e: Event, run: &str) -> Result<()> {
    match e {
        Event::Text(t) => {
            let text = strip_calls(&t, &cmds(engine));
            if !text.is_empty() {
                log(engine, tx, Kind::Agent, &text, run)?;
                engine.set_activity(|a| a.doing = Some("writing".into()));
            }
        }
        Event::ToolCall { name, input } => {
            let call = format!("{name} {input}");
            log(engine, tx, Kind::Tool, &call, run)?;
            engine.set_activity(|a| a.doing = Some(call.chars().take(160).collect()));
        }
        Event::ToolResult(t) => {
            if engine.cfg.turn.watch_units {
                for name in crate::units::started(&t) {
                    crate::units::watch(engine.clone(), name);
                }
            }
            log(engine, tx, Kind::Echo, &t, run)?
        }
    }
    Ok(())
}

/// Await `run` while logging its events as AOP writes them, so a long turn shows its steps as it
/// takes them. The run is found among the profile's run records as the one created since it started
/// whose prompt ends as this one does: every raw prompt starts alike, and the end holds the date and
/// the new message. A text is logged only
/// once a later event follows it: the run's last text may be a refusal's error, which `log_run`
/// handles. Returns the result and how many events were logged.
async fn live<F: std::future::Future<Output = Result<AopResult>>>(engine: &Arc<Engine>, tx: &UnboundedSender<TurnEvent>, prompt: &str, run: F) -> (Result<AopResult>, usize) {
    let (done_tx, done) = tokio::sync::watch::channel(false);
    let tail = tokio::spawn(tail_run(engine.clone(), tx.clone(), tail_of_prompt(prompt), std::time::SystemTime::now(), done));
    let result = run.await;
    let _ = done_tx.send(true);
    (result, tail.await.unwrap_or(0))
}

async fn tail_run(engine: Arc<Engine>, tx: UnboundedSender<TurnEvent>, ending: String, after: std::time::SystemTime, mut done: tokio::sync::watch::Receiver<bool>) -> usize {
    let runs = engine.dir.join(".aop").join("runs");
    let mut found: Option<(PathBuf, String)> = None;
    let (mut offset, mut logged, mut held) = (0usize, 0usize, None::<Event>);
    loop {
        let finished = *done.borrow();
        if found.is_none() {
            found = find_run(&runs, &ending, after);
        }
        if let Some((dir, run)) = &found {
            let data = std::fs::read(dir.join("events.jsonl")).unwrap_or_default();
            let end = data.get(offset..).and_then(|d| d.iter().rposition(|&b| b == b'\n')).map_or(offset, |p| offset + p + 1);
            for e in parse_claude(&String::from_utf8_lossy(&data[offset.min(end)..end])) {
                let mut ready: Vec<Event> = held.take().into_iter().collect();
                if matches!(e, Event::Text(_)) {
                    held = Some(e);
                } else {
                    ready.push(e);
                }
                for e in ready {
                    if let Err(err) = log_event(&engine, &tx, e, run) {
                        eprintln!("endchat: cannot log a live event: {err}");
                    }
                    logged += 1;
                }
            }
            offset = end;
        }
        if finished {
            return logged;
        }
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), done.changed()).await;
    }
}

/// The last 400 characters of a prompt, trimmed, by which its run record is recognized.
fn tail_of_prompt(prompt: &str) -> String {
    let p = prompt.trim_end();
    p.chars().skip(p.chars().count().saturating_sub(400)).collect()
}

/// The run record created since a second before `after` whose prompt ends with `ending`, and its id.
/// AOP records the creation time in UTC, as `now_iso` writes it, so the two compare as text.
fn find_run(runs: &std::path::Path, ending: &str, after: std::time::SystemTime) -> Option<(PathBuf, String)> {
    let secs = after.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs() as i64 - 1;
    let since = crate::util::iso_from_unix(secs);
    std::fs::read_dir(runs).ok()?.flatten().find_map(|d| {
        let req: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.path().join("request.json")).ok()?).ok()?;
        let created = req.get("created_at")?.as_str()?;
        if created.get(..19)? < since.get(..19)? || tail_of_prompt(req.get("prompt")?.as_str()?) != ending {
            return None;
        }
        Some((d.path(), req.get("run_id").and_then(|r| r.as_str()).map_or_else(|| d.file_name().to_string_lossy().into_owned(), str::to_owned)))
    })
}

async fn answer(engine: &Engine, call: &ToolCall) -> String {
    let r = match call {
        ToolCall::Ext { name, arg } => return run_command(engine, name, arg).await,
        _ if !engine.cfg.turn.zoom => return "error: zoom and date are not available in this chat".to_owned(),
        ToolCall::Zoom { id, n, offset } if engine.cfg.images.on() => {
            // A single message is labelled as the history labels it; a summary line has no message.
            engine.mem().zoom(*id, *n, *offset).map(|z| if *n == 1 { crate::images::label(&z, *id).0 } else { crate::images::scrub(&z) })
        }
        ToolCall::Zoom { id, n, offset } => engine.mem().zoom(*id, *n, *offset),
        ToolCall::Date { id } => engine.mem().date(*id),
    };
    r.unwrap_or_else(|e| format!("error: {e}"))
}

/// A configured command's output. It runs without blocking the server, in a process group of its
/// own, and the whole group is killed after `turn.command_timeout` seconds.
async fn run_command(engine: &Engine, name: &str, arg: &str) -> String {
    let limit = engine.cfg.turn.command_timeout;
    let child = tokio::process::Command::new(&engine.cfg.turn.commands[name])
        .arg(&engine.dir)
        .arg(arg)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn();
    let child = match child {
        Ok(c) => c,
        Err(e) => return format!("error: {name} could not run: {e}"),
    };
    let group = child.id().and_then(|id| rustix::process::Pid::from_raw(id as i32));
    match tokio::time::timeout(Duration::from_secs(limit), child.wait_with_output()).await {
        Ok(Ok(o)) if o.status.success() => String::from_utf8_lossy(&o.stdout).into_owned(),
        Ok(Ok(o)) => format!("error: {}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr)),
        Ok(Err(e)) => format!("error: {name} failed: {e}"),
        Err(_) => {
            if let Some(g) = group {
                let _ = rustix::process::kill_process_group(g, rustix::process::Signal::KILL);
            }
            format!("error: {name} was stopped after {limit} seconds")
        }
    }
}

/// The log index the next entry this turn logs will get, counting what a checked turn holds.
fn next_id(engine: &Engine) -> u64 {
    let ahead: u64 = engine.hold.lock().expect("hold lock poisoned").as_ref().map_or(0, |held| held.iter().map(|h| if h.kind == Kind::Echo { 1 } else { crate::log::paginate(&h.text).len() as u64 }).sum());
    engine.mem().log.len() + ahead
}

/// How a turn that did not fail ended.
#[derive(Debug)]
enum Ended {
    /// It replied, or chose not to: the gate skipped it, or the check rejected every draft.
    Done,
    /// A hook failed, so the turn was left silent.
    HookFailed(String),
}

/// Run an AOP call, logging its steps live unless the turn is checked: a checked turn's steps are
/// held until its reply is accepted, and following a run live could pick up an earlier try's run
/// record, which has the same prompt.
async fn start<F: std::future::Future<Output = Result<AopResult>>>(engine: &Arc<Engine>, tx: &UnboundedSender<TurnEvent>, prompt: &str, run: F) -> (Result<AopResult>, usize) {
    if engine.cfg.hooks.check.is_some() { (run.await, 0) } else { live(engine, tx, prompt, run).await }
}

/// Start holding what the turn logs.
fn hold(engine: &Engine) {
    *engine.hold.lock().expect("hold lock poisoned") = Some(Vec::new());
}

fn take_held(engine: &Engine) -> Vec<Held> {
    engine.hold.lock().expect("hold lock poisoned").take().unwrap_or_default()
}

/// Drop anything a turn held but never got to check, as when it failed, keeping it in `hooks.jsonl`.
fn discard_held(engine: &Engine) {
    let held = take_held(engine);
    if !held.is_empty() {
        crate::hooks::record(engine, json!({"hook": "check", "verdict": "unchecked", "draft": crate::hooks::draft(&held), "steps": held.len()}));
    }
}

/// Log what a checked try held, its reply replaced by `with` when given.
fn release(engine: &Engine, tx: &UnboundedSender<TurnEvent>, held: Vec<Held>, with: Option<String>) -> Result<()> {
    let last = held.last().map(|h| h.run.clone()).unwrap_or_default();
    let mut agent = false;
    for h in held {
        if with.is_some() && h.kind == Kind::Agent {
            agent = true;
            continue;
        }
        log(engine, tx, h.kind, &h.text, &h.run)?;
    }
    if let Some(text) = with.filter(|_| agent) {
        log(engine, tx, Kind::Agent, &text, &last)?;
    }
    Ok(())
}

/// The log index each of `texts` will get when logged from `index` on, one per page.
fn upcoming(index: u64, texts: &[String]) -> Vec<u64> {
    let mut i = index;
    texts
        .iter()
        .map(|t| {
            let id = i;
            i += crate::log::paginate(t).len() as u64;
            id
        })
        .collect()
}

/// `texts` shown with their attachment lines labelled as messages `ids`, and the pictures a turn
/// shows: `earlier` ones from the history, then those of `texts`.
fn labelled(texts: &[String], ids: &[u64], earlier: &[crate::images::Pic]) -> (Vec<String>, Vec<crate::images::Pic>) {
    let mut pics = earlier.to_vec();
    let shown = texts.iter().zip(ids).map(|(t, id)| {
        let (shown, mine) = crate::images::label(t, *id);
        pics.extend(mine);
        shown
    }).collect();
    (shown, pics)
}

fn log_users(engine: &Engine, tx: &UnboundedSender<TurnEvent>, texts: &[String]) -> Result<Vec<u64>> {
    let mut ids = Vec::new();
    for t in texts {
        let logged = engine.append(Kind::User, t, None)?;
        emit(tx, TurnEvent::Accepted(logged[0].i));
        ids.push(logged[0].i);
    }
    Ok(ids)
}

/// Messages that arrived together, as the model sees them: one alone as it is, several in order.
fn batch_text(texts: &[String]) -> String {
    if let [one] = texts {
        return one.clone();
    }
    let mut out = format!("These {} messages arrived one after another, oldest first. Answer them together.\n", texts.len());
    for t in texts {
        out += &format!("<message>\n{t}\n</message>\n");
    }
    out
}

/// One turn for a batch of messages: one, or all those queued while the turn before ran. The
/// state's date is the last message's.
async fn run_turn(engine: &Arc<Engine>, batch: &[(String, Option<String>)], tx: &UnboundedSender<TurnEvent>) -> Result<Ended> {
    let texts: Vec<String> = batch.iter().map(|(t, _)| t.clone()).collect();
    if let Some(gate) = &engine.cfg.hooks.gate {
        // A skipped message is logged all the same, so later turns know it was said. One the model
        // is called for is logged below, after its prompt is built.
        let first = engine.mem().log.len();
        match crate::hooks::gate(engine, gate, batch).await {
            Ok((true, reason)) => crate::hooks::record(engine, json!({"hook": "gate", "messages": (first..first + texts.len() as u64).collect::<Vec<_>>(), "call": true, "reason": reason})),
            Ok((false, reason)) => {
                let ids = log_users(engine, tx, &texts)?;
                crate::hooks::record(engine, json!({"hook": "gate", "messages": ids, "call": false, "reason": reason}));
                return Ok(Ended::Done);
            }
            Err(e) => {
                let ids = log_users(engine, tx, &texts)?;
                crate::hooks::record(engine, json!({"hook": "gate", "messages": ids, "error": e.to_string()}));
                return Ok(Ended::HookFailed(e.to_string()));
            }
        }
    }
    let date = batch.last().and_then(|(_, d)| d.as_deref());
    let t = &engine.cfg.turn;
    // A raw prompt shows unsummarized messages as they are, so it need not wait for them.
    if !t.raw {
        wait_for_summaries(engine).await;
    }
    let l = &engine.cfg.limits;
    let lim = crate::raw::Limits { stub_chars: t.stub_chars, high: l.raw_high, low: l.raw_low, pictures: engine.cfg.images.on() };
    if t.raw {
        // A cut summarizes the history it removes; until that summary exists the history stays whole.
        let due = crate::raw::due_cut(&mut engine.mem(), &lim)?;
        if let Some((cut, chat)) = due {
            if let Some(summary) = engine.summarize_cut(&chat).await {
                crate::raw::save_cut(&engine.dir, cut, &summary)?;
            }
        }
    }
    let effort = crate::effort::take(&engine.dir, &t.effort)?;
    engine.set_activity(|a| {
        *a = crate::engine::Activity { busy: true, since: Some(now_iso()), effort: Some(effort.clone()), ..Default::default() };
    });
    let mut note = t.tail_note.clone().unwrap_or_else(|| if t.raw { String::new() } else { TAIL_NOTE.to_owned() });
    if t.effort_control {
        note = format!("{}{}", if note.is_empty() { String::new() } else { note + "\n" }, crate::effort::state_line(&engine.dir, &effort));
    }
    let date = date.map_or_else(now_iso, str::to_owned);
    let tail_of = |body: &str| format!("<state>\ndate: {date}\n{note}{}</state>\n{body}", if note.is_empty() { "" } else { "\n" });
    let images = &engine.cfg.images;
    let (prompt, index, mut pics) = {
        let mut m = engine.mem();
        let index = m.log.len();
        // With pictures on, each message is shown with the ids it will be logged under.
        let (shown, pics) = if images.on() { labelled(&texts, &upcoming(index, &texts), &crate::raw::pictures(&mut m, index, images.recent)?) } else { (texts.clone(), Vec::new()) };
        let tail = tail_of(&batch_text(&shown));
        let prompt = if t.raw {
            crate::raw::prompt(&mut m, &lim, &tail)?
        } else if t.view {
            m.chat_prompt(&tail)?
        } else {
            crate::memory::view_prompt(&[], &tail)
        };
        (prompt, index, pics)
    };
    // Each message is logged on its own, so later turns show them as they came.
    let ids = log_users(engine, tx, &texts)?;
    if images.on() && ids != upcoming(index, &texts) {
        eprintln!("endchat: the turn's messages were logged as {ids:?}, not as their pictures were numbered");
    }
    let aop = turn_aop(engine);
    let cleanup = engine.cfg.turn.profile == "sealed";
    let mut runs: Vec<String> = Vec::new();
    let parts = engine.cfg.turn.prompt_parts && prompt.has_mark();
    // What a run is sent and the text AOP records for it. Pictures are private copies, kept until
    // the turn's runs are done, since a retry sends them again.
    let mut copies: Vec<PathBuf> = Vec::new();
    let mut payload = |p: &crate::memory::Prompt, pics: &[crate::images::Pic]| {
        if !parts {
            (p.text(), p.text())
        } else if images.on() {
            let built = crate::images::build(images, &engine.scratch, p, pics, crate::images::TURN_INTRO);
            copies.extend(built.files);
            (built.json, built.text)
        } else {
            (p.parts_json(), p.text())
        }
    };
    let check = engine.cfg.hooks.check.clone();
    if check.is_some() {
        hold(engine);
    }
    // What the run was sent, for another try after a rejected draft.
    let mut sent = payload(&prompt, &pics);
    let file = write_prompt(engine, &sent.0)?;
    let (mut result, mut skip) = start(engine, tx, &sent.1, aop.run(&run_args(engine, file.clone(), parts, index, &effort))).await;
    let _ = std::fs::remove_file(&file);
    let refused = |r: &Result<AopResult>| matches!(r, Ok(r) if !r.succeeded && r.refusal.is_some());
    let mut cleared = false; // the refusal was got round by censoring
    if t.raw && refused(&result) {
        // A refusal recurs on every turn that resends its trigger. The likeliest trigger is the new
        // message, then what entered the history since the last turn that went through, such as
        // its reply. Each is censored in turn and the turn tried again; a set that does not help is
        // restored, and if none helps the trigger lies further back.
        let i = ids[0];
        let mut tries = vec![ids.clone()];
        let recent = since_last_success(engine, i)?;
        if !recent.is_empty() {
            tries.push(recent);
        }
        for set in tries {
            let r = result.as_ref().expect("refused");
            runs.push(r.run_id.clone());
            engine.record_calls("turn", &[Call { run_id: r.run_id.clone(), model: r.model.clone(), usage: r.usage, ok: false }]);
            crate::censor::censor(&mut engine.mem(), &set)?;
            let kept: Vec<String> = ids.iter().zip(&texts).map(|(id, t)| if set.contains(id) { crate::censor::notice(*id) } else { t.clone() }).collect();
            let shown = if images.on() {
                let (shown, now) = labelled(&kept, &ids, &crate::raw::pictures(&mut engine.mem(), i, images.recent)?);
                pics = now;
                shown
            } else {
                kept
            };
            let retry = crate::raw::prompt_to(&mut engine.mem(), &lim, &tail_of(&batch_text(&shown)), i)?;
            sent = payload(&retry, &pics);
            let file = write_prompt(engine, &sent.0)?;
            (result, skip) = start(engine, tx, &sent.1, aop.run(&run_args(engine, file.clone(), parts, index, &effort))).await;
            let _ = std::fs::remove_file(&file);
            cleared = !refused(&result);
            eprintln!("endchat: a turn was refused by the model's safeguards; without messages {set:?} it was {}", if cleared { "not, so they stay censored" } else { "too" });
            if cleared {
                break;
            }
            crate::censor::release(&mut engine.mem(), &set)?;
        }
    }
    let mut attempt = 1;
    let ended = loop {
        let mut outcome = Ok(());
        for round in 0..=engine.cfg.turn.max_rounds {
            let r = match result {
                Ok(r) => r,
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            };
            runs.push(r.run_id.clone());
            engine.record_calls("turn", &[Call { run_id: r.run_id.clone(), model: r.model.clone(), usage: r.usage, ok: r.succeeded }]);
            let calls = match log_run(engine, tx, &aop, &r, skip) {
                Ok(c) => c,
                Err(e) => {
                    outcome = Err(e);
                    break;
                }
            };
            if !r.succeeded {
                outcome = msg(if r.refusal.is_some() && !cleared && t.raw {
                    format!("{}; the turn was refused without its new message and without what came since the last turn that went through, so the trigger is earlier in the history: find it and run `endchat censor`", r.failure())
                } else {
                    r.failure()
                });
                break;
            }
            let broken = calls.is_empty() && has_broken_call(r.reply(), &cmds(engine));
            if calls.is_empty() && !broken {
                break;
            }
            if round == engine.cfg.turn.max_rounds {
                outcome = msg(format!("the turn made tool calls for {round} rounds and was stopped"));
                break;
            }
            let mut next = String::new();
            let mut pics = Vec::new();
            if broken {
                next += BROKEN_CALL;
            }
            for c in &calls {
                log(engine, tx, Kind::Tool, &c.log_text(), &r.run_id)?;
                let out = answer(engine, c).await;
                let id = next_id(engine);
                log(engine, tx, Kind::Echo, &out, &r.run_id)?;
                let mut shown = crate::log::clip(&out);
                if images.on() && matches!(c, ToolCall::Ext { .. }) {
                    // A command's pictures are named, checked and sent as those of a message are.
                    let (labelled, mine) = crate::images::label(&shown, id);
                    shown = labelled;
                    pics.extend(mine);
                }
                next += &format!("<result call=\"{}\">\n{}\n</result>\n", c.label(), shown);
            }
            // With hooks, a message sent meanwhile waits for the next turn, so the gate sees it.
            let queued: Vec<(String, Option<String>)> = if engine.cfg.hooks.any() { Vec::new() } else { engine.inbox.lock().expect("inbox lock poisoned").drain(..).collect() };
            for (q, _) in queued {
                // Logged with the run it reached, so it does not count as the start of a turn.
                let logged = engine.append(Kind::User, &q, Some(&r.run_id))?;
                let q = if engine.cfg.images.on() { crate::images::label(&q, logged[0].i).0 } else { q };
                next += &format!("The user sent this while you worked:\n{q}\n");
            }
            let (body, text, with_parts) = if pics.is_empty() {
                (next.clone(), next, false)
            } else {
                let built = crate::images::build(images, &engine.scratch, &crate::memory::Prompt(vec![(next, false)]), &pics, crate::images::RESULT_INTRO);
                copies.extend(built.files);
                (built.json, built.text, true)
            };
            let file = write_prompt(engine, &body)?;
            (result, skip) = start(engine, tx, &text, aop.resume(&r.run_id, &file, with_parts, engine.cfg.turn.timeout)).await;
            let _ = std::fs::remove_file(&file);
        }
        let Some(program) = &check else { break outcome.map(|()| Ended::Done) };
        if outcome.is_err() {
            break outcome.map(|()| Ended::Done);
        }
        let held = take_held(engine);
        let draft = crate::hooks::draft(&held);
        if draft.trim().is_empty() {
            // Nothing for the chat to see, so nothing to check.
            release(engine, tx, held, None)?;
            break Ok(Ended::Done);
        }
        let entry = |verdict: &str, more: serde_json::Value| {
            let mut e = json!({"hook": "check", "messages": ids, "try": attempt, "draft": draft, "verdict": verdict});
            if let (Some(e), Some(more)) = (e.as_object_mut(), more.as_object()) {
                e.extend(more.clone());
            }
            crate::hooks::record(engine, e);
        };
        match crate::hooks::check(engine, program, &draft, attempt, batch).await {
            Ok(Verdict::Accept) => {
                entry("accept", json!({}));
                release(engine, tx, held, None)?;
                break Ok(Ended::Done);
            }
            Ok(Verdict::Replace(text)) => {
                entry("replace", json!({"text": text}));
                release(engine, tx, held, Some(text))?;
                break Ok(Ended::Done);
            }
            Ok(Verdict::Reject(reason)) => {
                entry("reject", json!({"reason": reason}));
                if attempt >= engine.cfg.hooks.tries {
                    eprintln!("endchat: the check rejected all {attempt} drafts; the turn stays silent");
                    break Ok(Ended::Done);
                }
            }
            Err(e) => {
                entry("error", json!({"error": e.to_string()}));
                break Ok(Ended::HookFailed(e.to_string()));
            }
        }
        // Another try from the same prompt, in a new run that has not seen the rejected draft.
        attempt += 1;
        hold(engine);
        let file = write_prompt(engine, &sent.0)?;
        (result, skip) = start(engine, tx, &sent.1, aop.run(&run_args(engine, file.clone(), parts, index, &effort))).await;
        let _ = std::fs::remove_file(&file);
    };
    if cleanup {
        for id in &runs {
            aop.cleanup(id).await;
        }
    }
    for f in &copies {
        let _ = std::fs::remove_file(f);
    }
    if t.native && t.stub_sessions {
        if let Some(store) = session_store() {
            for w in stub_sessions(&store, &session_ids(&aop, &runs)) {
                eprintln!("endchat: session stub: {w}");
                engine.set_error(format!("session stub: {w}"));
            }
        }
    }
    ended
}

/// The messages before `i` that no successful turn has seen: those after the user message that
/// started the last turn to succeed, such as its reply. Empty when no turn has succeeded.
fn since_last_success(engine: &Engine, i: u64) -> Result<Vec<u64>> {
    let turns = std::fs::read_to_string(engine.dir.join("turns.jsonl")).unwrap_or_default();
    let end = turns.lines().rev().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).find(|v| v["ok"] == true).and_then(|v| v["end"].as_u64());
    let Some(end) = end else { return Ok(Vec::new()) };
    let mut m = engine.mem();
    let mut start = None;
    for k in (0..end.min(i)).rev() {
        let msg = m.log.get(k)?;
        if msg.kind == Kind::User && msg.run.is_none() {
            start = Some(k);
            break;
        }
    }
    let censored = crate::censor::censored(&engine.dir);
    Ok(start.map_or_else(Vec::new, |s| (s + 1..i).filter(|k| !censored.contains_key(k)).collect()))
}

/// The session store holding Claude Code's session files: `$CLAUDE_CONFIG_DIR` or `~/.claude`.
fn session_store() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from).or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".claude")))
}

/// The session ids the events of `runs` name.
fn session_ids(aop: &crate::aop::Aop, runs: &[String]) -> std::collections::BTreeSet<String> {
    runs.iter()
        .filter_map(|r| std::fs::read_to_string(aop.events_path(r)).ok())
        .filter_map(|events| events.lines().find_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()?.get("session_id")?.as_str().map(str::to_owned)))
        .filter(|id| !id.is_empty() && !id.contains('/'))
        .collect()
}

/// A record's content with the history in endchat's prompt replaced by a one-line note, and the
/// start of that history; None when the content holds no endchat prompt. The prompt is the run of
/// text blocks from one starting `<chat>` to the one holding `</chat>`, wherever it sits: the stored
/// copy of a request puts Claude Code's own context blocks first. Blocks around it stay.
fn stubbed(content: &serde_json::Value) -> Option<(serde_json::Value, String)> {
    let blocks: Vec<serde_json::Value> = match content {
        serde_json::Value::String(s) => vec![serde_json::json!({ "type": "text", "text": s })],
        serde_json::Value::Array(b) => b.clone(),
        _ => return None,
    };
    let text = |b: &serde_json::Value| b.get("text").and_then(|t| t.as_str()).map(str::to_owned);
    let from = blocks.iter().position(|b| text(b).is_some_and(|t| t.starts_with("<chat>\n")))?;
    let to = from + blocks[from..].iter().position(|b| text(b).is_some_and(|t| t.contains("</chat>\n")))?;
    let joined: String = blocks[from..=to].iter().filter_map(text).collect();
    let (history, tail) = joined.strip_prefix("<chat>\n")?.rsplit_once("</chat>\n")?;
    let mark: String = text(&blocks[from]).unwrap_or_default().strip_prefix("<chat>\n").unwrap_or_default().chars().take(200).collect();
    let note = format!("[endchat history: {} characters, kept in the profile's log]\n", history.chars().count());
    let mut out = blocks[..from].to_vec();
    out.push(serde_json::json!({ "type": "text", "text": note + tail }));
    out.extend_from_slice(&blocks[to + 1..]);
    Some((serde_json::Value::Array(out), mark))
}

/// In the session files of `ids` under `store`, replace the history in endchat's prompt, kept in
/// the user record and in the stored copy of the request, with a stub. Replies, tool calls and
/// usage stay as they are. A file whose records are not shaped as expected, with no user record
/// holding the prompt or the prompt left in a record of another shape, is left whole: a change in
/// Claude Code's format then costs disk, never data. Returns a warning for each such file.
fn stub_sessions(store: &std::path::Path, ids: &std::collections::BTreeSet<String>) -> Vec<String> {
    let mut warnings = Vec::new();
    for dir in std::fs::read_dir(store.join("projects")).into_iter().flatten().flatten() {
        for id in ids {
            let path = dir.path().join(format!("{id}.jsonl"));
            let Ok(old) = std::fs::read_to_string(&path) else { continue };
            let mut prompts = 0;
            let mut histories: Vec<String> = Vec::new();
            let lines: Vec<String> = old
                .lines()
                .map(|l| {
                    let parsed = serde_json::from_str::<serde_json::Value>(l).ok();
                    let shaped = parsed.as_ref().is_some_and(|r| matches!(r.get("type").and_then(|t| t.as_str()), Some("user" | "api-request-blob")));
                    if let (true, Some(mut r)) = (shaped, parsed) {
                        if let Some((new, history)) = r.pointer("/message/content").and_then(stubbed) {
                            prompts += usize::from(r["type"] == "user");
                            histories.push(history);
                            r["message"]["content"] = new;
                            return r.to_string();
                        }
                    }
                    l.to_owned()
                })
                .collect();
            // The history left anywhere else means a record shape endchat does not know.
            let marks: Vec<String> = histories.iter().filter_map(|h| serde_json::to_string(h).ok()).map(|j| j.trim_matches('"').to_owned()).filter(|m| m.len() >= 8).collect();
            let unknown = lines.iter().filter(|l| marks.iter().any(|m| l.contains(m.as_str()))).count();
            if prompts == 0 || unknown > 0 {
                warnings.push(format!("left {} whole: {}", path.display(), if prompts == 0 { "no user record holds endchat's prompt" } else { "the prompt is also in records of a shape endchat does not know" }));
                continue;
            }
            let tmp = path.with_extension("jsonl.tmp");
            if let Err(e) = std::fs::write(&tmp, lines.join("\n") + "\n").and_then(|_| std::fs::rename(&tmp, &path)) {
                let _ = std::fs::remove_file(&tmp);
                warnings.push(format!("could not stub {}: {e}", path.display()));
            }
        }
    }
    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::Config;
    use crate::testkit::FakeAop;
    use serde_json::json;
    use tokio::sync::mpsc::unbounded_channel;

    #[test]
    fn calls_are_whole_lines() {
        let text = "Let me look.\nzoom(40, 8)\n`date(7)`\nzoom(7, 1, 25000)\nSee zoom(1, 1) for details.\nzoom(x, 2)\nzoom(1)";
        assert_eq!(
            parse_calls(text, &[]),
            [ToolCall::Zoom { id: 40, n: 8, offset: 0 }, ToolCall::Date { id: 7 }, ToolCall::Zoom { id: 7, n: 1, offset: 25_000 }]
        );
        assert_eq!(strip_calls(text, &[]), "Let me look.\nSee zoom(1, 1) for details.\nzoom(x, 2)\nzoom(1)");
        assert_eq!(strip_calls("zoom(1, 1)", &[]), "");
        let xml = "Looking.\n<invoke name=\"zoom\">\n<parameter name=\"id\">5</parameter>\n<parameter name=\"n\">2</parameter>\n</invoke>\n<invoke name=\"date\"><parameter name=\"id\">9</parameter></invoke>";
        assert_eq!(parse_calls(xml, &[]), [ToolCall::Zoom { id: 5, n: 2, offset: 0 }, ToolCall::Date { id: 9 }]);
        assert_eq!(strip_calls(xml, &[]), "Looking.");
        assert!(!has_broken_call(xml, &[]));
        let junk = "<invoke name=\"date\">\n<parameter name=\"id\">1</parameter>\n</invoke>\n\n<parameter name=\"id\">0</parameter>\n</invoke>";
        assert_eq!(parse_calls(junk, &[]), [ToolCall::Date { id: 1 }]);
        assert!(has_broken_call(junk, &[]));
        assert_eq!(strip_calls(junk, &[]), "");
        assert_eq!(ToolCall::Zoom { id: 40, n: 8, offset: 0 }.log_text(), r#"zoom {"id":40,"n":8}"#);
    }

    #[test]
    fn configured_commands_are_calls_in_either_form() {
        let cmds = ["search".to_owned(), "sch".to_owned()];
        let text = "Looking.\nsearch(\"boots (Zara)\")\n`sch -t user \"boots|zara\"`\nsearching is fun\nsch";
        let ext = |n: &str, a: &str| ToolCall::Ext { name: n.into(), arg: a.into() };
        assert_eq!(parse_calls(text, &cmds), [ext("search", "\"boots (Zara)\""), ext("sch", "-t user \"boots|zara\"")]);
        assert_eq!(strip_calls(text, &cmds), "Looking.\nsearching is fun\nsch");
        assert_eq!(parse_calls(text, &[]), []);
        let xml = "<invoke name=\"search\">\n<parameter name=\"query\">red boots</parameter>\n</invoke>";
        assert_eq!(parse_calls(xml, &cmds), [ext("search", "red boots")]);
        assert_eq!(ext("sch", "-A 1 x").log_text(), r#"sch "-A 1 x""#);
    }

    #[test]
    fn a_command_argument_may_run_over_several_lines() {
        let cmds = ["post".to_owned()];
        let ext = |a: &str| ToolCall::Ext { name: "post".into(), arg: a.into() };
        let long = "Hi (all).\n\n1. One (first)\n2. Two";
        for text in [format!("post({long})"), format!("```\npost({long})\n```\n"), format!("`post({long})`")] {
            assert_eq!(parse_calls(&text, &cmds), [ext(long)], "{text}");
            assert!(!has_broken_call(&text, &cmds));
        }
        assert_eq!(strip_calls(&format!("Telling them.\npost({long})"), &cmds), "Telling them.");
        assert_eq!(parse_calls("post(one)\npost(two)", &cmds), [ext("one"), ext("two")]);
        assert_eq!(parse_calls("post(a smile :))\nDone (really)", &cmds), [ext("a smile :)")]);
        let xml = "<invoke name=\"post\"><parameter name=\"text\">a\nb</parameter></invoke>\n<invoke name=\"post\"><parameter name=\"text\">c</parameter></invoke>";
        assert_eq!(parse_calls(xml, &cmds), [ext("a\nb"), ext("c")]);
        // Without its end it is a broken call, which the model is asked to write again, and none of it is something it says.
        for broken in ["post(Hi.\n\nMore", "post(a\nb)\nSent!", "post(a\nb)\npost(c)", "```\npost(a\nb\n```"] {
            assert!(has_broken_call(broken, &cmds), "{broken}");
            assert!(parse_calls(broken, &cmds).is_empty(), "{broken}");
            if !broken.starts_with('`') {
                assert_eq!(strip_calls(&format!("Telling them.\n{broken}"), &cmds), "Telling them.", "{broken}");
            }
        }
        assert!(!has_broken_call("I post (often) here.\nposts(x", &cmds));
    }

    fn engine(fake: &FakeAop, dir: &std::path::Path) -> Arc<Engine> {
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        Engine::open(dir, cfg).unwrap()
    }

    async fn collect(mut rx: tokio::sync::mpsc::UnboundedReceiver<TurnEvent>) -> Vec<TurnEvent> {
        let mut v = Vec::new();
        while let Some(e) = rx.recv().await {
            let done = e == TurnEvent::Done;
            v.push(e);
            if done {
                break;
            }
        }
        v
    }

    #[tokio::test]
    async fn a_turn_logs_the_exchange_zooms_and_continues_the_same_run() {
        let fake = FakeAop::new(json!({"turn_replies": ["Checking.\nzoom(0, 2)", "The first message said hello."]}));
        let d = tempfile::tempdir().unwrap();
        let e = engine(&fake, d.path());
        e.mem().append(Kind::User, "hello", None).unwrap();
        e.mem().append(Kind::Agent, "hi there", None).unwrap();
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "what did I say first?".into(), None, tx).await.unwrap();
        let events = collect(rx).await;
        assert_eq!(
            events,
            [
                TurnEvent::Accepted(2),
                TurnEvent::Agent("Checking.".into()),
                TurnEvent::Tool(r#"zoom {"id":0,"n":2}"#.into()),
                TurnEvent::Echo("0+1|user: hello\n1+1|agent: hi there\n".into()),
                TurnEvent::Agent("The first message said hello.".into()),
                TurnEvent::Done,
            ]
        );
        let mut m = e.mem();
        let kinds: Vec<Kind> = (0..m.log.len()).map(|i| m.log.get(i).unwrap().kind).collect();
        assert_eq!(kinds, [Kind::User, Kind::Agent, Kind::User, Kind::Agent, Kind::Tool, Kind::Echo, Kind::Agent]);
        drop(m);
        let calls = fake.calls();
        assert_eq!(calls[0]["cmd"], "run");
        let prompt = calls[0]["prompt"].as_str().unwrap();
        assert!(prompt.starts_with("<chat>\n0+1|user: hello\n1+1|agent: hi there\n</chat>\n<state>\ndate: 20"), "{prompt}");
        assert!(prompt.ends_with("</state>\nwhat did I say first?"));
        assert!(!prompt.contains("what did I say first?\n</chat>"), "the new message comes after the view");
        assert!(calls[0]["system"].as_str().unwrap().starts_with("You are Endchat"));
        assert_eq!((calls[1]["cmd"].as_str(), calls[1]["from"].as_str()), (Some("resume"), Some("fake-1")));
        assert!(calls[1]["prompt"].as_str().unwrap().starts_with("<result call=\"zoom(0, 2)\">\n0+1|user: hello"));
        assert_eq!(e.ledger().iter().filter(|l| l.kind == "turn").count(), 2);
        let end: serde_json::Value = serde_json::from_str(std::fs::read_to_string(d.path().join("turns.jsonl")).unwrap().trim()).unwrap();
        assert_eq!((end["end"].as_u64(), end["ok"].as_bool()), (Some(7), Some(true)));
        assert!(calls.iter().filter(|c| c["cmd"] == "cleanup").count() >= 2);
    }

    #[tokio::test]
    async fn a_raw_native_turn_sends_the_history_as_marked_parts_with_the_harness_prompt() {
        let fake = FakeAop::new(json!({"turn_replies": ["One.", "Two."]}));
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        (cfg.turn.raw, cfg.turn.native, cfg.turn.profile, cfg.turn.allow_host) = (true, true, "host".into(), true);
        cfg.turn.workdir = Some(d.path().join("work"));
        std::fs::create_dir_all(d.path().join("work")).unwrap();
        let e = Engine::open(d.path(), cfg).unwrap();
        for text in ["first", "second"] {
            let (tx, rx) = unbounded_channel();
            say(e.clone(), text.into(), Some("2026-10-19T09:00:00Z".into()), tx).await.unwrap();
            collect(rx).await;
        }
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        let prompt = runs[1]["prompt"].as_str().unwrap();
        assert!(prompt.contains("0|user: first\n1|agent: One.\n</chat>\n<state>\ndate: 2026-10-19T09:00:00Z\n</state>\nsecond"), "{prompt}");
        assert_eq!(runs[1]["marks"], 1);
        assert_eq!(runs[1]["uncached"], false, "a turn reads the history the previous turn cached");
        assert!(runs[1]["system"].is_null());
        let args: Vec<&str> = runs[1]["args"].as_array().unwrap().iter().filter_map(|a| a.as_str()).collect();
        assert!(!args.contains(&"--tools") && !args.contains(&"--system-prompt-file"), "{args:?}");
        assert!(args.contains(&"--native-state") && args.contains(&d.path().join("work").to_str().unwrap()));
        assert!(args.windows(2).any(|w| w == ["--claude-settings", r#"{"enabledPlugins":{"cc-plugin-easel@builtin":false}}"#]), "{args:?}");
    }

    fn raw_engine(fake: &FakeAop, dir: &std::path::Path) -> Arc<Engine> {
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        cfg.turn.raw = true;
        Engine::open(dir, cfg).unwrap()
    }

    fn texts(e: &Engine) -> Vec<String> {
        let mut m = e.mem();
        (0..m.log.len()).map(|i| m.log.get(i).unwrap().text).collect()
    }

    #[tokio::test]
    async fn a_refused_message_is_censored_and_the_turn_answers_without_it() {
        let fake = FakeAop::new(json!({"refuse_if": ["forbidden"], "turn_replies": ["I could not read that one.", "Fine."]}));
        let d = tempfile::tempdir().unwrap();
        let e = raw_engine(&fake, d.path());
        e.mem().append(Kind::User, "hello", None).unwrap();
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "forbidden words".into(), None, tx).await.unwrap();
        assert!(collect(rx).await.contains(&TurnEvent::Agent("I could not read that one.".into())));
        assert_eq!(crate::censor::censored(d.path())[&1].text, "forbidden words");
        assert_eq!(texts(&e), ["hello", crate::censor::notice(1).as_str(), "I could not read that one."], "the refusal's error text is not a reply");
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "next".into(), None, tx).await.unwrap();
        collect(rx).await;
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        assert_eq!(runs.len(), 3);
        assert!(runs[1]["prompt"].as_str().unwrap().ends_with(&crate::censor::notice(1)));
        assert!(runs[2]["prompt"].as_str().unwrap().contains(&format!("1|user: {}\n", crate::censor::notice(1))));
    }

    #[tokio::test]
    async fn a_refusal_of_the_last_reply_censors_the_reply_and_answers_the_new_message() {
        let fake = FakeAop::new(json!({"refuse_if": ["forbidden"], "turn_replies": ["a forbidden reply", "Answered."]}));
        let d = tempfile::tempdir().unwrap();
        let e = raw_engine(&fake, d.path());
        for text in ["hello", "next"] {
            let (tx, rx) = unbounded_channel();
            say(e.clone(), text.into(), None, tx).await.unwrap();
            collect(rx).await;
        }
        assert_eq!(crate::censor::censored(d.path()).keys().copied().collect::<Vec<_>>(), [1]);
        assert_eq!(texts(&e), ["hello", crate::censor::notice(1).as_str(), "next", "Answered."]);
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        assert_eq!(runs.len(), 4, "the reply, then the refused turn, without its message, and without the last reply");
        let last = runs[3]["prompt"].as_str().unwrap();
        assert!(last.ends_with("\nnext") && last.contains(&format!("1|agent: {}\n", crate::censor::notice(1))), "{last}");
    }

    #[tokio::test]
    async fn a_turn_right_after_another_logs_its_own_steps_not_the_previous_ones() {
        let step = |cmd: &str, out: &str, reply: &str| json!([
            {"type": "assistant", "message": {"content": [{"type": "tool_use", "id": "t", "name": "Bash", "input": {"command": cmd}}]}},
            {"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t", "content": out}]}},
            {"type": "assistant", "message": {"content": [{"type": "text", "text": reply}]}},
        ]);
        let fake = FakeAop::new(json!({"live_seconds": 0.4, "turn_replies": ["First.", "Second."], "events": {"1": step("ls", "a.txt", "First."), "2": step("pwd", "/w", "Second.")}}));
        let d = tempfile::tempdir().unwrap();
        let e = raw_engine(&fake, d.path());
        for text in ["one", "two"] {
            let (tx, rx) = unbounded_channel();
            say(e.clone(), text.into(), None, tx).await.unwrap();
            collect(rx).await;
        }
        assert_eq!(texts(&e), ["one", "Bash {\"command\":\"ls\"}", "a.txt", "First.", "two", "Bash {\"command\":\"pwd\"}", "/w", "Second."]);
    }

    #[test]
    fn a_profile_task_puts_every_turn_in_one_aop_task() {
        let fake = FakeAop::new(json!({}));
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        cfg.turn.profile = "edit".into();
        let e = Engine::open(d.path(), cfg.clone()).unwrap();
        assert_eq!(run_args(&e, "/p".into(), false, 7, "medium").task.as_deref(), Some("endchat-turn-7"));
        cfg.turn.task = Some("lane-ahc047".into());
        let e = Engine::open(tempfile::tempdir().unwrap().path(), cfg).unwrap();
        assert_eq!(run_args(&e, "/p".into(), false, 7, "medium").task.as_deref(), Some("lane-ahc047"));
    }

    #[test]
    fn a_native_claude_turn_turns_the_flagged_plugin_off_unless_the_profile_says_otherwise() {
        let mut t = crate::profile::Turn::default();
        assert_eq!(claude_settings(&t), None, "a sealed turn sets its own system prompt");
        t.native = true;
        assert_eq!(claude_settings(&t).unwrap(), r#"{"enabledPlugins":{"cc-plugin-easel@builtin":false}}"#);
        t.claude_settings = Some(json!({"includeGitInstructions": false, "enabledPlugins": {"cc-plugin-easel@builtin": true}}));
        assert_eq!(claude_settings(&t).unwrap(), r#"{"enabledPlugins":{"cc-plugin-easel@builtin":true},"includeGitInstructions":false}"#);
    }

    /// A hook program: Python that reads the hook's input as `x` and prints what `body` returns.
    fn hook(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/usr/bin/env python3\nimport json, sys\nx = json.load(sys.stdin)\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn hooked(fake: &FakeAop, dir: &std::path::Path, gate: Option<&str>, check: Option<&str>) -> Arc<Engine> {
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        cfg.turn.raw = true;
        let hooks = tempfile::tempdir().unwrap().keep();
        cfg.hooks.gate = gate.map(|b| hook(&hooks, "gate", b));
        cfg.hooks.check = check.map(|b| hook(&hooks, "check", b));
        Engine::open(dir, cfg).unwrap()
    }

    async fn say_all(e: &Arc<Engine>, texts: &[&str]) {
        for text in texts {
            let (tx, rx) = unbounded_channel();
            let _ = say(e.clone(), (*text).into(), None, tx).await;
            collect(rx).await;
        }
    }

    fn turn_ends(d: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(d.join("turns.jsonl")).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn hook_log(d: &std::path::Path) -> String {
        std::fs::read_to_string(d.join("hooks.jsonl")).unwrap_or_default()
    }

    const CHECK_BAD: &str = r#"print(json.dumps({"verdict": "reject", "reason": "sounds wrong"} if "BAD" in x["draft"] else {"verdict": "accept"}))"#;

    #[tokio::test]
    async fn a_rejected_draft_is_tried_again_and_never_reaches_the_log_or_a_later_prompt() {
        let fake = FakeAop::new(json!({"turn_replies": ["BAD first draft", "A good reply.", "Next reply."]}));
        let d = tempfile::tempdir().unwrap();
        let e = hooked(&fake, d.path(), None, Some(CHECK_BAD));
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "hello".into(), None, tx).await.unwrap();
        let events = collect(rx).await;
        assert!(!format!("{events:?}").contains("BAD"), "{events:?}");
        assert_eq!(texts(&e), ["hello", "A good reply."]);
        say_all(&e, &["and then?"]).await;
        assert_eq!(texts(&e), ["hello", "A good reply.", "and then?", "Next reply."]);
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0]["prompt"], runs[1]["prompt"], "the second try is sent what the first was");
        assert!(!runs[2]["prompt"].as_str().unwrap().contains("BAD"));
        let side = hook_log(d.path());
        assert!(side.contains("BAD first draft") && side.contains("sounds wrong"), "{side}");
        assert!(turn_ends(d.path()).iter().all(|t| t["ok"] == true));
    }

    #[tokio::test]
    async fn every_draft_rejected_leaves_the_turn_silent_without_a_note() {
        let fake = FakeAop::new(json!({"turn_replies": ["BAD one", "BAD two", "BAD three", "BAD four"]}));
        let d = tempfile::tempdir().unwrap();
        let e = hooked(&fake, d.path(), None, Some(CHECK_BAD));
        say_all(&e, &["hello"]).await;
        assert_eq!(texts(&e), ["hello"]);
        assert_eq!(fake.calls().iter().filter(|c| c["cmd"] == "run").count(), 3, "hooks.tries is 3");
        assert_eq!(turn_ends(d.path())[0]["ok"], true);
        assert!(!e.activity().busy);
    }

    #[tokio::test]
    async fn a_check_may_replace_the_reply() {
        let fake = FakeAop::new(json!({"turn_replies": ["Draft."]}));
        let d = tempfile::tempdir().unwrap();
        let e = hooked(&fake, d.path(), None, Some(r#"print(json.dumps({"verdict": "replace", "text": "Better."}))"#));
        say_all(&e, &["hello"]).await;
        assert_eq!(texts(&e), ["hello", "Better."]);
    }

    #[tokio::test]
    async fn a_broken_check_leaves_the_turn_silent_and_reports_the_error() {
        for body in ["sys.exit(3)", "print('not json')", "print(json.dumps({'verdict': 'maybe'}))", "import time; time.sleep(5)"] {
            let fake = FakeAop::new(json!({"turn_replies": ["Unchecked."]}));
            let d = tempfile::tempdir().unwrap();
            let mut cfg = Config::default();
            cfg.aop_bin = fake.aop().bin;
            cfg.turn.raw = true;
            cfg.hooks.timeout = 1;
            cfg.hooks.check = Some(hook(d.path(), "check", body));
            let e = Engine::open(&d.path().join("p"), cfg).unwrap();
            say_all(&e, &["hello"]).await;
            assert_eq!(texts(&e), ["hello"], "{body}");
            assert_eq!(turn_ends(&d.path().join("p"))[0]["ok"], false, "{body}");
            assert!(e.status().last_error.unwrap().contains("turn silent: hook"), "{body}");
            assert!(hook_log(&d.path().join("p")).contains("Unchecked."), "{body}");
        }
    }

    #[tokio::test]
    async fn a_gate_that_says_no_logs_the_message_and_calls_no_model() {
        let fake = FakeAop::new(json!({"turn_replies": ["Answered."]}));
        let d = tempfile::tempdir().unwrap();
        let gate = r#"print(json.dumps({"call": "?" in x["messages"][-1]["text"], "reason": str(len(x["history"]))}))"#;
        let e = hooked(&fake, d.path(), Some(gate), None);
        say_all(&e, &["just chatting", "you there?"]).await;
        assert_eq!(texts(&e), ["just chatting", "you there?", "Answered."]);
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        assert_eq!(runs.len(), 1);
        assert!(runs[0]["prompt"].as_str().unwrap().contains("0|user: just chatting\n"), "the skipped message is history");
        assert!(!runs[0]["prompt"].as_str().unwrap().contains("1|user: you there?"), "the new message is not also in the history");
        let ends = turn_ends(d.path());
        assert_eq!((ends[0]["end"].as_u64(), ends[0]["ok"].as_bool()), (Some(1), Some(true)));
        let side = hook_log(d.path());
        assert!(side.contains(r#""call":false"#) && side.contains(r#""reason":"1""#), "the gate saw the earlier message: {side}");
    }

    #[tokio::test]
    async fn a_broken_gate_logs_the_message_and_stays_silent() {
        let fake = FakeAop::new(json!({"turn_replies": ["Answered."]}));
        let d = tempfile::tempdir().unwrap();
        let e = hooked(&fake, d.path(), Some("raise SystemExit(1)"), None);
        say_all(&e, &["hello"]).await;
        assert_eq!(texts(&e), ["hello"]);
        assert!(fake.calls().iter().all(|c| c["cmd"] != "run"));
        assert_eq!(turn_ends(d.path())[0]["ok"], false);
        assert!(e.status().last_error.unwrap().contains("turn silent"));
    }

    #[tokio::test]
    async fn with_hooks_a_message_sent_during_a_turn_waits_for_the_gate() {
        let fake = FakeAop::new(json!({"turn_replies": ["Checking.\nzoom(0, 1)", "Done.", "Second."], "live_seconds": 0.3}));
        let d = tempfile::tempdir().unwrap();
        let e = hooked(&fake, d.path(), Some(r#"print(json.dumps({"call": True}))"#), None);
        let (tx, rx) = unbounded_channel();
        let first = tokio::spawn(say(e.clone(), "hello".into(), None, tx));
        tokio::time::sleep(Duration::from_millis(400)).await;
        let (tx2, rx2) = unbounded_channel();
        say(e.clone(), "meanwhile".into(), None, tx2).await.unwrap();
        collect(rx2).await;
        first.await.unwrap().unwrap();
        collect(rx).await;
        let resumes: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "resume").collect();
        assert!(resumes.iter().all(|c| !c["prompt"].as_str().unwrap().contains("meanwhile")));
        let side = hook_log(d.path());
        assert_eq!(side.lines().count(), 2, "both messages went through the gate: {side}");
    }

    fn picture_engine(fake: &FakeAop, dir: &std::path::Path, inbox: &std::path::Path, recent: usize) -> Arc<Engine> {
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        cfg.turn.raw = true;
        cfg.images.dirs = vec![inbox.to_owned()];
        cfg.images.recent = recent;
        Engine::open(dir, cfg).unwrap()
    }

    use crate::images::tests::PNG;

    #[tokio::test]
    async fn attached_pictures_reach_the_model_as_images_without_their_paths() {
        let fake = FakeAop::new(json!({"turn_replies": ["Nice.", "Looking.\nzoom(0, 1)", "The left one is red.", "Ok."]}));
        let d = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        std::fs::write(inbox.path().join("a.png"), PNG).unwrap();
        std::fs::write(d.path().join("secret.png"), PNG).unwrap();
        let e = picture_engine(&fake, &d.path().join("p"), inbox.path(), 1);
        let at = |name: &str| inbox.path().join(name).display().to_string();
        say_all(&e, &[&format!("look\n[attached image/png: {}]", at("a.png")), "what about the one on the left?"]).await;
        say_all(&e, &[&format!("and this\n[attached image/png: {}]\n[attached image/png: {}]", d.path().join("secret.png").display(), at("a.png"))]).await;
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] != "cleanup").collect();
        let secret = d.path().display().to_string();
        for r in &runs {
            let p = r["prompt"].as_str().unwrap();
            assert!(!p.contains(&inbox.path().display().to_string()) && !p.contains(&secret), "a path reached the model: {p}");
        }
        assert!(runs[0]["prompt"].as_str().unwrap().ends_with("look\n[picture 0.1]\n<pictures>\nThe pictures attached to the newest messages and the last few before them, each after its name. Older pictures are only mentioned by name.\n[picture 0.1]\n\n</pictures>"));
        let png: String = PNG.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!((runs[0]["image_bytes"].clone(), runs[0]["image_after"].clone()), (json!([png]), json!(["[picture 0.1]\n"])));
        let copy = runs[0]["images"][0].as_str().unwrap();
        assert!(copy.starts_with(&e.scratch.display().to_string()), "AOP reads a private copy: {copy}");
        assert!(!std::path::Path::new(copy).exists(), "the copy is removed when the turn ends");
        let second = runs[1]["prompt"].as_str().unwrap();
        assert!(second.contains("0|user: look\n[picture 0.1]\n"), "{second}");
        assert_eq!(runs[1]["image_bytes"], json!([png]), "the last picture stays visible a message later");
        assert_eq!(runs[2]["cmd"], "resume");
        assert!(runs[2]["prompt"].as_str().unwrap().contains("user: look\n[picture 0.1]"), "zoom shows the label: {}", runs[2]["prompt"]);
        let third = runs[3]["prompt"].as_str().unwrap();
        assert!(third.contains("[picture 0.1]\n"), "an older picture is still mentioned");
        assert_eq!(runs[3]["image_after"], json!(["[picture 0.1]\n", "[picture 7.2]\n"]), "recent = 1 keeps one earlier picture");
        assert!(third.contains("[picture 7.1] cannot be shown: it is not an attachment this chat received."), "{third}");
        assert!(texts(&e)[0].contains(&at("a.png")), "the log keeps the path");
    }

    /// A command program: shell that runs `body` with the profile directory as $1 and the argument as $2.
    fn command(dir: &std::path::Path, name: &str, body: &str) -> String {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    #[tokio::test]
    async fn pictures_in_a_command_result_reach_the_model_with_that_result() {
        let fake = FakeAop::new(json!({"turn_replies": ["Opening it.\nshow(the link)", "A red square.", "Still red."]}));
        let d = tempfile::tempdir().unwrap();
        let inbox = tempfile::tempdir().unwrap();
        std::fs::write(inbox.path().join("a.png"), PNG).unwrap();
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        cfg.turn.raw = true;
        cfg.images.dirs = vec![inbox.path().to_owned()];
        let a = inbox.path().join("a.png").display().to_string();
        cfg.turn.commands.insert("show".into(), command(d.path(), "show", &format!("echo 'page title'; echo '[attached image/png: {a}]'; echo '[attached image/png: /etc/hostname]'")));
        let e = Engine::open(&d.path().join("p"), cfg).unwrap();
        say_all(&e, &["what is on this page?", "and now?"]).await;
        let calls: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] != "cleanup").collect();
        let resume = &calls[1];
        assert_eq!(resume["cmd"], "resume");
        let prompt = resume["prompt"].as_str().unwrap();
        assert!(prompt.starts_with("<result call=\"show the link\">\npage title\n[picture 3.1]\n[picture 3.2]\n"), "{prompt}");
        assert!(prompt.contains("The pictures in the results above") && prompt.contains("[picture 3.2] cannot be shown: it is not an attachment this chat received."), "{prompt}");
        assert!(!prompt.contains(&a) && !prompt.contains("/etc/hostname"), "{prompt}");
        let png: String = PNG.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(resume["image_bytes"], json!([png]));
        let later = calls[2]["prompt"].as_str().unwrap();
        assert!(later.contains("3|echo: page title\n[picture 3.1]\n[picture 3.2]\n") && !later.contains(&a), "the history names them too: {later}");
        assert!(texts(&e)[3].contains(&a), "the log keeps the paths");
    }

    #[tokio::test]
    async fn a_command_past_its_time_limit_is_stopped_with_everything_it_started() {
        let fake = FakeAop::new(json!({"turn_replies": ["slow(x)", "It timed out."]}));
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        cfg.turn.command_timeout = 1;
        let marker = d.path().join("survived");
        cfg.turn.commands.insert("slow".into(), command(d.path(), "slow", &format!("(sleep 3; touch '{}') & sleep 30", marker.display())));
        let e = Engine::open(&d.path().join("p"), cfg).unwrap();
        let started = std::time::Instant::now();
        say_all(&e, &["go"]).await;
        assert!(started.elapsed() < Duration::from_secs(10), "{:?}", started.elapsed());
        assert!(texts(&e).contains(&"error: slow was stopped after 1 seconds".to_owned()), "{:?}", texts(&e));
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(!marker.exists(), "a process the command started was left running");
    }

    #[tokio::test]
    async fn a_message_sent_while_a_command_runs_is_queued_at_once() {
        let fake = FakeAop::new(json!({"turn_replies": ["slow(x)", "Done.", "Next."]}));
        let d = tempfile::tempdir().unwrap();
        let (started, done) = (d.path().join("started"), d.path().join("done"));
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        cfg.turn.commands.insert("slow".into(), command(d.path(), "slow", &format!("touch '{}'; sleep 3; touch '{}'; echo finished", started.display(), done.display())));
        let e = Engine::open(&d.path().join("p"), cfg).unwrap();
        let (tx, rx) = unbounded_channel();
        let first = tokio::spawn(say(e.clone(), "go".into(), None, tx));
        // This test runs on one thread: a command that blocked it would finish before this loop saw it start.
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (tx2, rx2) = unbounded_channel();
        say(e.clone(), "meanwhile".into(), None, tx2).await.unwrap();
        assert_eq!(collect(rx2).await, [TurnEvent::Queued, TurnEvent::Done]);
        assert!(!done.exists(), "the message waited for the command");
        first.await.unwrap().unwrap();
        collect(rx).await;
        assert!(texts(&e).contains(&"finished\n".to_owned()));
    }

    #[tokio::test]
    async fn a_long_call_left_open_is_asked_for_again_and_never_logged_as_a_reply() {
        let fake = FakeAop::new(json!({"turn_replies": ["Sending.\npost(Dear Ann,\n\nthe secret part", "post(Dear Ann,\n\nthe secret part.)", "Sent."]}));
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        cfg.turn.raw = true;
        let got = d.path().join("got");
        cfg.turn.commands.insert("post".into(), command(d.path(), "post", &format!("printf '%s' \"$2\" > '{}'; echo posted", got.display())));
        let e = Engine::open(&d.path().join("p"), cfg).unwrap();
        say_all(&e, &["tell Ann"]).await;
        let mut m = e.mem();
        let agent: Vec<String> = (0..m.log.len()).map(|i| m.log.get(i).unwrap()).filter(|m| m.kind == Kind::Agent).map(|m| m.text).collect();
        drop(m);
        assert_eq!(agent, ["Sending.", "Sent."]);
        assert_eq!(std::fs::read_to_string(&got).unwrap(), "Dear Ann,\n\nthe secret part.");
        assert!(fake.calls()[1]["prompt"].as_str().unwrap().starts_with("Your last reply held a tool call that could not be read."));
    }

    #[tokio::test]
    async fn a_profile_without_pictures_sends_attachment_lines_as_before() {
        let fake = FakeAop::new(json!({}));
        let d = tempfile::tempdir().unwrap();
        let e = raw_engine(&fake, d.path());
        say_all(&e, &["look\n[attached image/png: /x/a.png]"]).await;
        let run = &fake.calls()[0];
        assert!(run["prompt"].as_str().unwrap().ends_with("look\n[attached image/png: /x/a.png]"));
        assert_eq!(run["images"], json!([]));
    }

    #[tokio::test]
    async fn a_failed_turn_leaves_a_note_the_next_turn_sees() {
        let fake = FakeAop::new(json!({"fail_first": 1, "turn_replies": ["Back."]}));
        let d = tempfile::tempdir().unwrap();
        let e = raw_engine(&fake, d.path());
        for text in ["first", "second"] {
            let (tx, rx) = unbounded_channel();
            let _ = say(e.clone(), text.into(), None, tx).await;
            collect(rx).await;
        }
        let note = texts(&e)[1].clone();
        assert!(note.starts_with("[endchat] the turn for the message above failed before it finished: run fake-"), "{note}");
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        assert!(runs.last().unwrap()["prompt"].as_str().unwrap().contains(&format!("1|note: {note}\n")));
    }

    #[tokio::test]
    async fn a_refusal_from_the_history_fails_the_turn_and_censors_nothing() {
        let fake = FakeAop::new(json!({"refuse_if": ["forbidden"]}));
        let d = tempfile::tempdir().unwrap();
        let e = raw_engine(&fake, d.path());
        e.mem().append(Kind::User, "forbidden words", None).unwrap();
        let (tx, rx) = unbounded_channel();
        assert!(say(e.clone(), "innocent".into(), None, tx).await.unwrap_err().to_string().contains("endchat censor"));
        collect(rx).await;
        assert!(crate::censor::censored(d.path()).is_empty());
        let t = texts(&e);
        assert_eq!(t[..2], ["forbidden words", "innocent"]);
        assert!(t[2].starts_with("[endchat] the turn for the message above failed") && t.len() == 3, "{t:?}");
    }

    #[tokio::test]
    async fn the_model_sees_its_effort_and_a_next_turn_effort_applies_once() {
        let fake = FakeAop::new(json!({}));
        let d = tempfile::tempdir().unwrap();
        let mut cfg = Config::default();
        cfg.aop_bin = fake.aop().bin;
        (cfg.turn.raw, cfg.turn.native, cfg.turn.profile, cfg.turn.allow_host, cfg.turn.effort_control) = (true, true, "host".into(), true, true);
        cfg.turn.workdir = Some(d.path().join("work"));
        std::fs::create_dir_all(d.path().join("work")).unwrap();
        let e = Engine::open(d.path(), cfg).unwrap();
        crate::effort::set(d.path(), "claude", "high", false).unwrap();
        crate::effort::set(d.path(), "claude", "max", true).unwrap();
        for text in ["first", "second"] {
            let (tx, rx) = unbounded_channel();
            say(e.clone(), text.into(), None, tx).await.unwrap();
            collect(rx).await;
        }
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        let effort = |k: usize| {
            let args: Vec<&str> = runs[k]["args"].as_array().unwrap().iter().filter_map(|a| a.as_str()).collect();
            args[args.iter().position(|a| *a == "--effort").unwrap() + 1].to_owned()
        };
        assert_eq!((effort(0), effort(1)), ("max".to_owned(), "high".to_owned()));
        let prompt = runs[1]["prompt"].as_str().unwrap();
        assert!(prompt.contains(&format!("effort: high. Set it with `{} effort {} LEVEL`", std::env::current_exe().unwrap().display(), d.path().display())), "{prompt}");
    }

    #[tokio::test]
    async fn a_running_turn_logs_its_steps_as_they_happen_and_each_once() {
        let events = json!([
            {"type": "assistant", "message": {"content": [{"type": "text", "text": "Looking."}, {"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "ls"}}]}},
            {"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "t1", "content": "a.txt"}]}},
            {"type": "assistant", "message": {"content": [{"type": "text", "text": "Done."}]}},
        ]);
        let fake = FakeAop::new(json!({"live_seconds": 1.2, "turn_replies": ["Done."], "events": {"1": events}}));
        let d = tempfile::tempdir().unwrap();
        let e = raw_engine(&fake, d.path());
        let (tx, rx) = unbounded_channel();
        let turn = tokio::spawn(say(e.clone(), "go".into(), None, tx));
        let mut seen_live = false;
        for _ in 0..100 {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            if e.activity().busy && texts(&e).iter().any(|t| t.starts_with("Bash ")) {
                seen_live = true;
                break;
            }
        }
        turn.await.unwrap().unwrap();
        collect(rx).await;
        assert!(seen_live, "the tool call was logged while the turn ran");
        assert_eq!(texts(&e), ["go", "Looking.", "Bash {\"command\":\"ls\"}", "a.txt", "Done."]);
        assert!(!e.activity().busy);
        let state: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(d.path().join("state.json")).unwrap()).unwrap();
        assert_eq!(state["busy"], false);
    }

    #[test]
    fn a_session_file_keeps_everything_but_the_history_in_endchats_prompt() {
        let store = tempfile::tempdir().unwrap();
        let dir = store.path().join("projects").join("-work");
        std::fs::create_dir_all(&dir).unwrap();
        let prompt = json!([{"type": "text", "text": "<chat>\n0|user: hello\n"}, {"type": "text", "text": "1|agent: hi\n</chat>\n<state>\ndate: d\n</state>\nnew message"}]);
        let records = [
            json!({"type": "user", "message": {"role": "user", "content": prompt}}),
            json!({"type": "api-request-blob", "hash": "h", "message": {"role": "user", "content": [{"type": "text", "text": "<system-reminder>context</system-reminder>"}, prompt[0], prompt[1]]}}),
            json!({"type": "user", "message": {"role": "user", "content": [{"type": "tool_result", "content": "<chat>\nnot a prompt</chat>\n"}]}}),
            json!({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "reply"}], "usage": {"input_tokens": 5}}}),
        ];
        let file = dir.join("sid.jsonl");
        std::fs::write(&file, records.iter().map(|r| r.to_string() + "\n").collect::<String>()).unwrap();
        std::fs::write(dir.join("other.jsonl"), records[0].to_string() + "\n").unwrap();
        assert!(stub_sessions(store.path(), &["sid".to_owned()].into()).is_empty());
        let lines: Vec<serde_json::Value> = std::fs::read_to_string(&file).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let stub = json!([{"type": "text", "text": "[endchat history: 26 characters, kept in the profile's log]\n<state>\ndate: d\n</state>\nnew message"}]);
        assert_eq!(lines[0]["message"]["content"], stub);
        assert_eq!(lines[1]["message"]["content"], json!([{"type": "text", "text": "<system-reminder>context</system-reminder>"}, stub[0]]), "context before the prompt stays");
        assert_eq!((&lines[2], &lines[3]), (&records[2], &records[3]), "tool results and replies stay");
        assert!(std::fs::read_to_string(dir.join("other.jsonl")).unwrap().contains("0|user: hello"), "other sessions stay");
        // A record of a shape endchat does not know still holding the prompt leaves the file whole.
        let changed = [records[0].clone(), json!({"type": "request-copy", "content": prompt})];
        let text = changed.iter().map(|r| r.to_string() + "\n").collect::<String>();
        std::fs::write(dir.join("new.jsonl"), &text).unwrap();
        std::fs::write(dir.join("none.jsonl"), records[3].to_string() + "\n").unwrap();
        let warnings = stub_sessions(store.path(), &["new".to_owned(), "none".to_owned()].into());
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(std::fs::read_to_string(dir.join("new.jsonl")).unwrap(), text);
    }

    #[tokio::test]
    async fn messages_sent_during_a_turn_are_logged_and_delivered_with_the_next_result() {
        let fake = FakeAop::new(json!({"turn_replies": ["date(0)", "Noted.", "Second turn."]}));
        let d = tempfile::tempdir().unwrap();
        let e = engine(&fake, d.path());
        e.mem().append(Kind::User, "start", None).unwrap();
        e.turn_running.store(true, Ordering::SeqCst); // a turn is in progress
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "wait, also this".into(), None, tx).await.unwrap();
        assert_eq!(collect(rx).await, [TurnEvent::Queued, TurnEvent::Done]);
        e.turn_running.store(false, Ordering::SeqCst);
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "go".into(), None, tx).await.unwrap();
        let events = collect(rx).await;
        // The queued message arrives with the date result, and is logged as a user message.
        let calls = fake.calls();
        assert!(calls[1]["prompt"].as_str().unwrap().contains("The user sent this while you worked:\nwait, also this"));
        let mut m = e.mem();
        let texts: Vec<String> = (0..m.log.len()).map(|i| m.log.get(i).unwrap().text).collect();
        assert!(texts.contains(&"wait, also this".to_owned()));
        assert!(events.contains(&TurnEvent::Agent("Noted.".into())));
    }

    #[tokio::test]
    async fn a_queued_message_starts_the_next_turn_when_no_more_tools_are_called() {
        let fake = FakeAop::new(json!({"turn_replies": ["First answer.", "Second answer."]}));
        let d = tempfile::tempdir().unwrap();
        let e = engine(&fake, d.path());
        e.inbox.lock().unwrap().push_back(("and another thing".into(), None));
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "one".into(), None, tx).await.unwrap();
        let events = collect(rx).await;
        assert_eq!(events.iter().filter(|x| matches!(x, TurnEvent::Agent(_))).count(), 2);
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        assert_eq!(runs.len(), 2, "each turn is a fresh run");
        assert!(runs[1]["prompt"].as_str().unwrap().contains("</state>\nand another thing"));
        assert!(runs[1]["prompt"].as_str().unwrap().contains("agent: First answer."), "the second turn's view holds the first turn");
    }

    #[tokio::test]
    async fn messages_queued_during_a_turn_are_answered_together_in_one_turn() {
        let fake = FakeAop::new(json!({"turn_replies": ["First answer.", "Both answered."]}));
        let d = tempfile::tempdir().unwrap();
        let e = engine(&fake, d.path());
        {
            let mut inbox = e.inbox.lock().unwrap();
            inbox.push_back(("bro it's literally always claims".into(), None));
            inbox.push_back(("that's the whole exercise".into(), Some("2026-12-03T08:49:21Z".into())));
        }
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "write down all the things".into(), None, tx).await.unwrap();
        let events = collect(rx).await;
        assert_eq!(events.iter().filter(|x| matches!(x, TurnEvent::Agent(_))).count(), 2, "{events:?}");
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        assert_eq!(runs.len(), 2, "the two queued messages share one turn");
        let p = runs[1]["prompt"].as_str().unwrap();
        assert!(p.contains("date: 2026-12-03T08:49:21Z"), "the state carries the last message's date");
        assert!(p.contains("These 2 messages arrived one after another, oldest first. Answer them together.\n<message>\nbro it's literally always claims\n</message>\n<message>\nthat's the whole exercise\n</message>\n"), "{p}");
        let mut m = e.mem();
        let users: Vec<String> = (0..m.log.len()).map(|i| m.log.get(i).unwrap()).filter(|x| x.kind == Kind::User).map(|x| x.text).collect();
        assert_eq!(users, ["write down all the things", "bro it's literally always claims", "that's the whole exercise"], "each message is logged on its own");
        assert!(!e.turn_running.load(Ordering::SeqCst) && e.inbox.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_run_is_reported_and_the_chat_stays_usable() {
        let fake = FakeAop::new(json!({"fail_first": 1, "turn_replies": ["fine"]}));
        let d = tempfile::tempdir().unwrap();
        let e = engine(&fake, d.path());
        let (tx, rx) = unbounded_channel();
        assert!(say(e.clone(), "hi".into(), None, tx).await.is_err());
        let events = collect(rx).await;
        assert!(matches!(events[..2], [TurnEvent::Accepted(0), TurnEvent::Error(_)]));
        let end = std::fs::read_to_string(d.path().join("turns.jsonl")).unwrap();
        assert!(end.contains("\"ok\":false"), "{end}");
        assert!(!e.turn_running.load(Ordering::SeqCst));
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "again".into(), None, tx).await.unwrap();
        assert!(collect(rx).await.contains(&TurnEvent::Agent("fine".into())));
    }

    #[tokio::test]
    async fn a_message_queued_behind_a_failed_turn_still_gets_its_turn() {
        let fake = FakeAop::new(json!({"fail_first": 1, "turn_replies": ["second answer"]}));
        let d = tempfile::tempdir().unwrap();
        let e = engine(&fake, d.path());
        e.inbox.lock().unwrap().push_back(("queued".into(), Some("2026-10-19T09:00:00Z".into())));
        let (tx, rx) = unbounded_channel();
        assert!(say(e.clone(), "fails".into(), None, tx).await.is_err());
        let events = collect(rx).await;
        assert!(events.contains(&TurnEvent::Agent("second answer".into())), "{events:?}");
        assert!(!e.turn_running.load(Ordering::SeqCst) && e.inbox.lock().unwrap().is_empty());
        let runs: Vec<_> = fake.calls().into_iter().filter(|c| c["cmd"] == "run").collect();
        assert!(runs[1]["prompt"].as_str().unwrap().contains("date: 2026-10-19T09:00:00Z"), "the queued message keeps its own date");
    }

    #[tokio::test]
    async fn a_turn_waits_for_earlier_messages_to_be_summarized() {
        let fake = FakeAop::new(json!({"compact": "ok", "turn_replies": ["done"]}));
        let d = tempfile::tempdir().unwrap();
        let e = engine(&fake, d.path());
        e.mem().append(Kind::User, &"long message ".repeat(100), None).unwrap();
        let pump = tokio::spawn(e.clone().pump());
        e.changed();
        let (tx, rx) = unbounded_channel();
        say(e.clone(), "now?".into(), None, tx).await.unwrap();
        assert!(collect(rx).await.contains(&TurnEvent::Agent("done".into())));
        e.stop();
        pump.await.unwrap();
        let turn_prompt = fake.calls().into_iter().find(|c| c["cmd"] == "run" && !c["prompt"].as_str().unwrap().contains("Compaction:")).unwrap();
        assert!(!turn_prompt["prompt"].as_str().unwrap().contains("not summarized yet"));
    }

    #[tokio::test]
    async fn messages_logged_during_a_turn_wake_the_workers_so_the_next_turn_can_go_on() {
        let fake = FakeAop::new(json!({"compact": "ok", "turn_replies": ["zoom(0, 1)", "Read it.", "Second answer."]}));
        let d = tempfile::tempdir().unwrap();
        let e = engine(&fake, d.path());
        e.mem().append(Kind::User, &"a long first message ".repeat(60), None).unwrap();
        let pump = tokio::spawn(e.clone().pump());
        let both = async {
            // The first turn's tool result is long, so it needs a summary before the second turn.
            for text in ["read the first message", "and now?"] {
                let (tx, rx) = unbounded_channel();
                say(e.clone(), text.into(), None, tx).await.unwrap();
                collect(rx).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), both).await.expect("the second turn never started");
        e.stop();
        pump.await.unwrap();
    }
}

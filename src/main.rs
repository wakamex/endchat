//! endchat: a chat that never ends, with a summary tree for memory and AOP for every model call.

mod aop;
mod censor;
mod compact;
mod effort;
mod engine;
mod error;
mod events;
mod hooks;
mod images;
#[cfg(test)]
mod live;
mod log;
mod memory;
mod profile;
mod prompts;
mod raw;
mod sched;
mod search;
mod server;
mod sim;
mod store;
#[cfg(test)]
mod testkit;
mod tree;
mod turn;
mod units;
mod util;
mod view;

use clap::{Parser, Subcommand};
use engine::Engine;
use error::{Error, Result};
use profile::Profile;
use serde_json::{Value, json};
use std::path::PathBuf;
use std::process::ExitCode;

/// The version and the commit the binary was built from (see build.rs).
pub const BUILD: &str = concat!(env!("CARGO_PKG_VERSION"), " (", env!("ENDCHAT_COMMIT"), ")");

#[derive(Parser)]
#[command(version = BUILD, about = "A chat that never ends: every message logged, memory kept as a tree of summaries, every model call made through AOP. With no command, chat with the profile main.")]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
    /// With no command: also print tool calls and their results while chatting with `main`
    #[arg(short, long)]
    verbose: bool,
}

#[derive(Subcommand)]
enum Command {
    /// Own a profile: hold its lock, run the compaction workers, and serve the control socket
    Serve {
        /// Profile name under ~/.endchat, or a directory path
        profile: String,
    },
    /// Load a history file into a profile and wait until it is fully summarized
    Import {
        profile: String,
        /// JSON array of {"kind": "user"|"agent"|"note", "text": ..., "date": "2026-10-08T12:00:00Z"}
        file: PathBuf,
        /// Give up waiting for summaries after this many seconds
        #[arg(long, default_value_t = 21_600)]
        timeout_secs: u64,
        /// Append this many messages at a time and wait for their summaries before the next batch,
        /// as a live chat would; 0 appends everything at once
        #[arg(long, default_value_t = 25)]
        pace: usize,
        /// With turn.raw, into an empty profile: a summary of the chat before this history, which
        /// raw prompts then start with until their first cut
        #[arg(long)]
        summary: Option<PathBuf>,
    },
    /// Send a message and print the reply (runs the turn itself when no server is running)
    Say {
        profile: String,
        text: Vec<String>,
        /// The date the model is told it is, instead of now
        #[arg(long)]
        date: Option<String>,
        /// Also print tool calls and their results to stderr
        #[arg(short, long)]
        verbose: bool,
    },
    /// Chat interactively: each line is a message, and replies print as they arrive
    /// (talks to the running server, or owns the profile itself when none runs)
    Chat {
        profile: String,
        /// Also print tool calls and their results
        #[arg(short, long)]
        verbose: bool,
    },
    /// With turn.raw: make the cut that is due now, summarizing what it removes, without waiting
    /// for the next turn. --from restarts from the start of the log, with FILE as the summary of
    /// what came before it, to redo cuts made since
    Cut {
        profile: String,
        #[arg(long, value_name = "FILE")]
        from: Option<PathBuf>,
    },
    /// Replace the text of the messages IDS in the log with a one-line notice, keeping the
    /// originals in censored.json, such as a message the model's safeguards refuse; --release puts
    /// the originals back. With no IDS, list the censored messages
    Censor {
        profile: String,
        ids: Vec<u64>,
        #[arg(long)]
        release: bool,
    },
    /// Show the effort turns run at, or set LEVEL as the default from now on, or with --next for
    /// the next turn only; --reset goes back to the config's turn.effort
    Effort {
        profile: String,
        level: Option<String>,
        #[arg(long)]
        next: bool,
        #[arg(long)]
        reset: bool,
    },
    /// Message count, view size, unsummarized count, running calls, cache ratios, last error
    Status { profile: String },
    /// Print what the model would see for zoom(ID, N)
    Zoom {
        profile: String,
        id: u64,
        n: u64,
        /// Character offset into a long message
        #[arg(long, default_value_t = 0)]
        offset: usize,
    },
    /// Verify the log, tree, and views against each other; exit nonzero on a mismatch
    Check { profile: String },
    /// Print the messages of a profile's log that match a regular expression
    Search {
        profile: String,
        pattern: String,
        /// Only messages of this kind (user, agent, tool, echo, work, note); repeat for more
        #[arg(short, long)]
        kind: Vec<String>,
        /// Only the newest N matches
        #[arg(short, long)]
        newest: Option<usize>,
        /// Also print N messages before and after each match
        #[arg(short = 'C', long, default_value_t = 0)]
        context: u64,
        /// Ignore case
        #[arg(short, long)]
        ignore_case: bool,
        /// Characters shown of each message, around its first match
        #[arg(long, default_value_t = 2000)]
        chars: usize,
    },
    /// Replay a synthetic chat against a model of the prompt cache
    Sim {
        #[arg(long, default_value_t = 3000)]
        messages: u64,
        /// Seconds between messages
        #[arg(long, default_value_t = 30)]
        interval_secs: u64,
        /// Seconds a stub compaction takes
        #[arg(long, default_value_t = 4)]
        latency_secs: u64,
        /// Merge the chat view to this many lines after every message instead of batching
        #[arg(long)]
        every_message_lines: Option<usize>,
        /// Send every call of a burst at once instead of the first alone
        #[arg(long)]
        no_prime: bool,
        /// Compare merge timing on the view alone, as the gist does, over --messages messages
        #[arg(long)]
        compare_gist: bool,
        /// Replay an `import` history file instead of a synthetic chat (uses --pace)
        #[arg(long)]
        history: Option<PathBuf>,
        /// With --history: replay at the messages' own timestamps with a 1-hour cache lifetime
        #[arg(long)]
        real_time: bool,
        /// With --history: messages appended at a time before waiting for summaries; 0 is all at once
        #[arg(long, default_value_t = 0)]
        pace: usize,
    },
}

fn open_engine(profile: &str) -> Result<(PathBuf, std::sync::Arc<Engine>)> {
    let dir = Profile::locate(profile)?;
    let p = Profile::open(&dir)?;
    let engine = Engine::open(&dir, p.config.clone())?;
    // The lock lives as long as the process: leak the guard rather than thread it through.
    std::mem::forget(p);
    Ok((dir, engine))
}

/// Ask the running server, or open the profile directly when none is running.
async fn query(profile: &str, req: Value) -> Result<Vec<Value>> {
    let dir = Profile::locate(profile)?;
    let mut out = Vec::new();
    if server::ask(&dir, &req, |v| out.push(v)).await? {
        return Ok(out);
    }
    let (_, engine) = open_engine(profile)?;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let request: server::Request = serde_json::from_value(req).map_err(Error::from)?;
    server::handle(&engine, request, tx).await;
    while let Ok(v) = rx.try_recv() {
        out.push(v);
    }
    Ok(out)
}

async fn run(cli: Cli) -> Result<ExitCode> {
    // With no command, chat with the default profile.
    let command = cli.command.unwrap_or(Command::Chat { profile: "main".into(), verbose: cli.verbose });
    match command {
        Command::Serve { profile } => {
            let (_, engine) = open_engine(&profile)?;
            server::serve(engine).await?;
        }
        Command::Import { profile, file, timeout_secs, pace, summary } => return import(&profile, &file, timeout_secs, pace, summary.as_deref()).await,
        Command::Say { profile, text, date, verbose } => {
            let text = text.join(" ");
            if text.trim().is_empty() {
                return Err(Error::Msg("nothing to say".into()));
            }
            let dir = Profile::locate(&profile)?;
            let mut failed = false;
            let mut on_line = |v: Value| {
                let t = v["text"].as_str().unwrap_or("");
                match v["event"].as_str() {
                    Some("agent") => println!("{t}"),
                    Some("tool") if verbose => eprintln!("> {t}"),
                    Some("echo") if verbose => eprintln!("< {t}"),
                    Some("queued") => eprintln!("queued: a turn is running; the message reaches it between tool calls"),
                    Some("error") => {
                        eprintln!("error: {t}");
                        failed = true;
                    }
                    _ => {}
                }
            };
            let req = json!({"cmd": "say", "text": text, "date": date});
            if !server::ask(&dir, &req, &mut on_line).await? {
                // No server: run the turn here, with compaction workers for what the turn logs.
                let (_, engine) = open_engine(&profile)?;
                let pump = tokio::spawn(engine.clone().pump());
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                let request: server::Request = serde_json::from_value(req).map_err(Error::from)?;
                server::handle(&engine, request, tx).await;
                while let Ok(v) = rx.try_recv() {
                    on_line(v);
                }
                engine.stop();
                let _ = pump.await;
                engine.mem().save_views()?;
            }
            return Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS });
        }
        Command::Chat { profile, verbose } => return chat(&profile, verbose).await,
        Command::Cut { profile, from } => {
            let (dir, engine) = open_engine(&profile)?;
            if !engine.cfg.turn.raw {
                return Err(Error::Msg("cut needs turn.raw".into()));
            }
            if let Some(f) = from {
                raw::save_cut(&dir, 0, &std::fs::read_to_string(f)?)?;
            }
            let l = &engine.cfg.limits;
            let lim = raw::Limits { stub_chars: engine.cfg.turn.stub_chars, high: l.raw_high, low: l.raw_low, pictures: engine.cfg.images.on() };
            let due = raw::due_cut(&mut engine.mem(), &lim)?;
            let Some((cut, chat)) = due else {
                println!("no cut is due: the raw history is under raw_high");
                return Ok(ExitCode::SUCCESS);
            };
            let Some(summary) = engine.summarize_cut(&chat).await else { return Ok(ExitCode::FAILURE) };
            raw::save_cut(&dir, cut, &summary)?;
            println!("cut at message {cut}; summary of {} characters saved in raw.json", summary.chars().count());
        }
        Command::Censor { profile, ids, release } => return Ok(print_reply(query(&profile, json!({"cmd": "censor", "ids": ids, "release": release})).await?)),
        Command::Effort { profile, level, next, reset } => {
            let dir = Profile::locate(&profile)?;
            let cfg = crate::profile::Config::load(&dir)?;
            if reset {
                effort::save(&dir, &effort::Effort::default())?;
            }
            if let Some(level) = level {
                effort::set(&dir, &cfg.turn.agent, &level, next)?;
            }
            print!("{}", effort::describe(&dir, &cfg.turn.effort));
        }
        Command::Status { profile } => return Ok(print_reply(query(&profile, json!({"cmd": "status"})).await?)),
        Command::Zoom { profile, id, n, offset } => return Ok(print_reply(query(&profile, json!({"cmd": "zoom", "id": id, "n": n, "offset": offset})).await?)),
        Command::Check { profile } => return Ok(print_reply(query(&profile, json!({"cmd": "check"})).await?)),
        Command::Search { profile, pattern, kind, newest, context, ignore_case, chars } => {
            let pattern = regex::RegexBuilder::new(&pattern).case_insensitive(ignore_case).build().map_err(|e| Error::Msg(e.to_string()))?;
            print!("{}", search::run(&Profile::locate(&profile)?, &search::Query { pattern, kinds: kind, newest, context, chars })?);
        }
        Command::Sim { messages, interval_secs, latency_secs, every_message_lines, no_prime, compare_gist, history, real_time, pace } => {
            if let Some(file) = history {
                let items: Vec<Imported> = serde_json::from_str(&std::fs::read_to_string(file)?).map_err(Error::from)?;
                let dir = tempfile::tempdir_in(std::env::temp_dir())?;
                let mut cfg = sim::SimConfig { latency_ms: latency_secs * 1000, prime_first: !no_prime, real_tails: true, ..Default::default() };
                if real_time {
                    cfg.ttl_ms = 3_600_000;
                    let history: Vec<_> = items.into_iter().map(|m| (m.kind, m.text, util::unix_from_iso(&m.date).unwrap_or(0))).collect();
                    println!("{:#?}", sim::run_real_time(dir.path(), &history, &cfg)?);
                } else {
                    let history: Vec<_> = items.into_iter().map(|m| (m.kind, m.text)).collect();
                    println!("{:#?}", sim::run_import(dir.path(), &history, pace, &cfg)?);
                }
            } else if compare_gist {
                let (every, batched, lines) = sim::compare_gist(messages, every_message_lines.unwrap_or(192));
                println!("view lines rewritten per message, over the second half of {messages} messages");
                println!("merged to {} lines after every message: {every:.1}", every_message_lines.unwrap_or(192));
                println!("batched between 64 KB and 128 KB ({lines:.0} lines on average): {batched:.2}");
            } else {
                let dir = tempfile::tempdir_in(std::env::temp_dir())?;
                let cfg = sim::SimConfig {
                    messages,
                    interval_ms: interval_secs * 1000,
                    latency_ms: latency_secs * 1000,
                    every_message_lines,
                    prime_first: !no_prime,
                    ..Default::default()
                };
                println!("{:#?}", sim::run(dir.path(), &cfg)?);
            }
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[derive(serde::Deserialize)]
struct Imported {
    kind: log::Kind,
    text: String,
    date: String,
}

/// Append a history file, let the workers summarize it, and report what that cost.
async fn import(profile: &str, file: &std::path::Path, timeout_secs: u64, pace: usize, summary: Option<&std::path::Path>) -> Result<ExitCode> {
    let items: Vec<Imported> = serde_json::from_str(&std::fs::read_to_string(file)?).map_err(Error::from)?;
    let (dir, engine) = open_engine(profile)?;
    if let Some(path) = summary {
        if !engine.cfg.turn.raw || engine.mem().log.len() > 0 || dir.join("raw.json").exists() {
            return Err(Error::Msg("--summary needs turn.raw and an empty profile".into()));
        }
        raw::save_cut(&dir, 0, &std::fs::read_to_string(path)?)?;
    }
    let started = std::time::Instant::now();
    let before = engine.ledger().len();
    let existing = engine.mem().log.len();
    let mut seen = 0u64;
    let remaining: Vec<&Imported> = items
        .iter()
        .filter(|m| {
            let pages = if m.kind == log::Kind::Echo { 1 } else { log::paginate(&m.text).len() as u64 };
            let keep = seen >= existing;
            seen += pages;
            keep
        })
        .collect();
    let pump = tokio::spawn(engine.clone().pump());
    let limit = std::time::Duration::from_secs(timeout_secs);
    let mut done = true;
    for batch in remaining.chunks(if pace == 0 { remaining.len().max(1) } else { pace }) {
        for m in batch {
            engine.mem().append_dated(m.kind, &m.text, None, &m.date)?;
        }
        engine.changed();
        if pace > 0 {
            if !engine.wait_idle(limit).await {
                // A batch that does not finish (for example expired credentials) would make every
                // later batch wait out the limit as well.
                done = false;
                break;
            }
            engine.mem().settle_views()?;
        }
    }
    if done {
        done = engine.wait_idle(limit).await;
    }
    engine.stop();
    let _ = pump.await;
    engine.mem().settle_views()?;
    engine.mem().save_views()?;
    let calls: Vec<_> = engine.ledger().into_iter().skip(before).collect();
    let sum = |f: fn(&tree::Usage) -> u64| calls.iter().filter_map(|c| c.usage.as_ref()).map(f).sum::<u64>();
    let report = json!({
        "complete": done,
        "messages": engine.mem().log.len(),
        "calls": calls.len(),
        "failed_calls": calls.iter().filter(|c| !c.ok).count(),
        "input_tokens": sum(|u| u.input_tokens),
        "cached_input_tokens": sum(|u| u.cached_input_tokens),
        "output_tokens": sum(|u| u.output_tokens),
        "seconds": started.elapsed().as_secs(),
        "last_error": engine.status().last_error,
    });
    println!("{report}");
    Ok(if done { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

/// How `chat` shows one event of a `say`, or None for an event it leaves out.
fn chat_line(v: &Value, verbose: bool) -> Option<String> {
    let t = v["text"].as_str().unwrap_or("");
    match v["event"].as_str() {
        Some("agent") => Some(format!("{t}\n")),
        Some("tool") if verbose => Some(format!("> {t}")),
        Some("echo") if verbose => Some(format!("< {}", t.lines().take(20).collect::<Vec<_>>().join("\n< "))),
        Some("queued") => Some("(queued: a turn is running; the message reaches it between tool calls)".into()),
        Some("error") => Some(format!("error: {t}")),
        _ => None,
    }
}

/// How a followed event shows in the chat: everything the profile logs, from any sender, and the
/// turn starting and ending. `sent` holds lines typed here, which the terminal already shows.
struct Follow {
    verbose: bool,
    sent: std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>,
    page: String,
    /// When the running turn started, while one runs.
    busy: Option<String>,
    /// The id after the last message shown, where a new follow request resumes.
    next: Option<u64>,
}

impl Follow {
    fn line(&mut self, v: &Value) -> Option<String> {
        let t = v["text"].as_str().unwrap_or("");
        if v["event"] == "state" {
            let s = &v["state"];
            let was = self.busy.take();
            if s["busy"].as_bool().unwrap_or(false) {
                self.busy = Some(s["since"].as_str().unwrap_or_default().to_owned());
                return was.is_none().then(|| format!("· working{}", s["effort"].as_str().map_or(String::new(), |e| format!(" at effort {e}"))));
            }
            let took = was.as_deref().and_then(util::unix_from_iso).zip(util::unix_from_iso(&util::now_iso())).map(|(a, b)| (b - a) / 60);
            return was.map(|_| format!("· idle{}", took.map_or(String::new(), |m| format!(" after {m} min"))));
        }
        if v["event"] != "message" {
            return None;
        }
        if let Some(i) = v["i"].as_u64() {
            self.next = Some(i + 1);
        }
        if v["more"].as_bool().unwrap_or(false) {
            self.page.push_str(t);
            return None;
        }
        let text = std::mem::take(&mut self.page) + t;
        match v["kind"].as_str() {
            Some("agent") => Some(format!("{text}\n")),
            Some("user") => {
                let mut sent = self.sent.lock().expect("sent lock poisoned");
                match sent.iter().position(|s| *s == text) {
                    Some(k) => {
                        sent.remove(k);
                        None
                    }
                    None => Some(format!("» {}", text.replace('\n', "\n  "))),
                }
            }
            Some("tool") if self.verbose => Some(format!("> {}", text.chars().take(300).collect::<String>())),
            Some("echo") if self.verbose => Some(format!("< {}", text.lines().take(12).collect::<Vec<_>>().join("\n< "))),
            Some(k @ ("note" | "work")) => Some(format!("[{k}] {text}")),
            _ => None,
        }
    }
}

type Printer = std::sync::Arc<std::sync::Mutex<Option<Box<dyn rustyline::ExternalPrinter + Send>>>>;

/// Show a line above the prompt while one is being typed, or print it when there is no terminal.
fn chat_print(printer: &Printer, line: String) {
    match printer.lock().expect("printer lock poisoned").as_mut() {
        Some(p) => {
            let _ = p.print(line + "\n");
        }
        None => println!("{line}"),
    }
}

/// A line-based chat with one profile. Lines are read on their own thread, so a message can be
/// typed while a turn runs and reaches it as a queued message; replies print above the prompt.
/// Through the profile's server when one runs; otherwise this process owns the profile, with its
/// compaction workers, until the chat ends.
async fn chat(profile: &str, verbose: bool) -> Result<ExitCode> {
    use std::io::IsTerminal;
    let dir = Profile::locate(profile)?;
    let local = match server::ask(&dir, &json!({"cmd": "status"}), |_| {}).await? {
        true => None,
        false => {
            let (_, engine) = open_engine(profile)?;
            let pump = tokio::spawn(engine.clone().pump());
            Some((engine, pump))
        }
    };
    eprintln!(
        "endchat chat: {} ({}). Each line is a message; end a line with \\ to go on to the next; Ctrl-D ends.",
        dir.display(),
        if local.is_some() { "no server running, so this process owns the profile" } else { "through its server, showing everything it logs" }
    );
    let history = dir.join("chat-history.txt");
    let mut editor = rustyline::DefaultEditor::new().map_err(|e| Error::Msg(e.to_string()))?;
    let _ = editor.load_history(&history);
    let printer: Printer = std::sync::Arc::new(std::sync::Mutex::new(match std::io::stdin().is_terminal() {
        true => editor.create_external_printer().ok().map(|p| Box::new(p) as Box<dyn rustyline::ExternalPrinter + Send>),
        false => None,
    }));
    let (send, mut lines) = tokio::sync::mpsc::unbounded_channel::<String>();
    let input = std::thread::spawn(move || {
        let mut message = String::new();
        loop {
            match editor.readline(if message.is_empty() { "› " } else { "… " }) {
                Ok(line) => {
                    // A line ending in a backslash goes on to the next; a paste arrives whole.
                    if let Some(head) = line.strip_suffix('\\') {
                        message += head;
                        message.push('\n');
                        continue;
                    }
                    message += &line;
                    let text = std::mem::take(&mut message).trim().to_owned();
                    if text.is_empty() {
                        continue;
                    }
                    let _ = editor.add_history_entry(&text);
                    if send.send(text).is_err() {
                        break;
                    }
                }
                Err(rustyline::error::ReadlineError::Interrupted) => message.clear(),
                Err(_) => break,
            }
        }
        let _ = editor.save_history(&history);
    });
    let sent = std::sync::Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
    let follower = local.is_none().then(|| {
        let (dir, printer) = (dir.clone(), printer.clone());
        let mut f = Follow { verbose, sent: sent.clone(), page: String::new(), busy: None, next: None };
        tokio::spawn(async move {
            // A restarted server is followed again from the message after the last one shown.
            let mut lost = false;
            loop {
                let req = match f.next {
                    Some(n) => json!({"cmd": "follow", "from": n}),
                    None => json!({"cmd": "follow", "back": 6}),
                };
                let connected = server::ask(&dir, &req, |v| {
                    if std::mem::take(&mut lost) {
                        chat_print(&printer, "· following again".into());
                    }
                    if let Some(l) = f.line(&v) {
                        chat_print(&printer, l);
                    }
                })
                .await;
                if !lost && !matches!(connected, Ok(false)) {
                    lost = true;
                    f.busy = None;
                    chat_print(&printer, "· lost the server; following again when it is back".into());
                }
                tokio::time::sleep(std::time::Duration::from_secs(2)).await;
            }
        })
    });
    let mut turns = tokio::task::JoinSet::new();
    while let Some(text) = lines.recv().await {
        let req = json!({"cmd": "say", "text": text});
        let printer = printer.clone();
        match &local {
            None => {
                let dir = dir.clone();
                sent.lock().expect("sent lock poisoned").push_back(text.clone());
                // The follower shows the turn; only what it cannot show is printed here.
                turns.spawn(async move {
                    let shown = server::ask(&dir, &req, |v| {
                        if matches!(v["event"].as_str(), Some("queued" | "error")) {
                            if let Some(l) = chat_line(&v, verbose) {
                                chat_print(&printer, l);
                            }
                        }
                    });
                    if !matches!(shown.await, Ok(true)) {
                        chat_print(&printer, "error: the server is not answering; start it with endchat serve, or chat again".into());
                    }
                });
            }
            Some((engine, _)) => {
                let engine = engine.clone();
                turns.spawn(async move {
                    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
                    let Ok(request) = serde_json::from_value::<server::Request>(req) else { return };
                    let turn = tokio::spawn(async move { server::handle(&engine, request, tx).await });
                    while let Some(v) = rx.recv().await {
                        if let Some(l) = chat_line(&v, verbose) {
                            chat_print(&printer, l);
                        }
                    }
                    let _ = turn.await;
                });
            }
        }
    }
    while turns.join_next().await.is_some() {}
    let _ = input.join();
    if let Some(f) = follower {
        f.abort();
    }
    if let Some((engine, pump)) = local {
        engine.stop();
        let _ = pump.await;
        engine.mem().save_views()?;
    }
    Ok(ExitCode::SUCCESS)
}

fn print_reply(lines: Vec<Value>) -> ExitCode {
    let mut ok = true;
    for v in &lines {
        print!("{}", v["text"].as_str().unwrap_or(""));
        ok &= v["ok"].as_bool().unwrap_or(true);
    }
    if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}

#[tokio::main]
async fn main() -> ExitCode {
    match run(Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("endchat: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_chat_shows_messages_from_elsewhere_hides_its_own_lines_and_marks_turns() {
        let mut f = Follow { verbose: false, sent: Default::default(), page: String::new(), busy: None, next: None };
        f.sent.lock().unwrap().push_back("typed here".into());
        let msg = |kind: &str, text: &str| json!({"event": "message", "kind": kind, "text": text, "more": false});
        assert_eq!(f.line(&msg("user", "typed here")), None);
        assert_eq!(f.line(&msg("user", "[agent-job] done\nexit 0")), Some("» [agent-job] done\n  exit 0".into()));
        assert_eq!(f.line(&msg("tool", "Bash {}")), None, "tools show only with -v");
        assert_eq!(f.line(&msg("agent", "Hi.")), Some("Hi.\n".into()));
        let state = |busy: bool| json!({"event": "state", "state": {"busy": busy, "since": util::now_iso(), "effort": "xhigh"}});
        assert_eq!(f.line(&state(true)), Some("· working at effort xhigh".into()));
        assert_eq!(f.line(&state(true)), None, "only the start and end of a turn show");
        assert_eq!(f.line(&state(false)), Some("· idle after 0 min".into()));
        assert_eq!(f.line(&json!({"event": "message", "kind": "agent", "text": "one ", "more": true})), None);
        assert_eq!(f.line(&msg("agent", "message")), Some("one message\n".into()), "pages join");
    }
}

//! A profile directory: its lock and its configuration.

use crate::error::{Error, Result, msg};
use rustix::fs::{FlockOperation, flock};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Compactor {
    pub agent: String,
    pub model: String,
    pub effort: String,
    /// Concurrent AOP calls.
    pub workers: usize,
    /// Largest reply accepted without a retry. 512 restores the gist's strict rule.
    pub accept_bytes: usize,
    /// Largest reply kept after the last retry when every attempt was over `accept_bytes`.
    pub hard_bytes: usize,
    pub timeout: u64,
    /// Send the view as blocks with one cache mark (`aop --prompt-parts`).
    pub prompt_parts: bool,
    /// Summarize every message into the tree. Off, nothing is summarized per message, which only
    /// `turn.raw` can do without: it summarizes once at each cut instead.
    pub tree: bool,
}

impl Default for Compactor {
    fn default() -> Self {
        Self {
            agent: "claude".into(),
            model: "haiku".into(),
            effort: "medium".into(),
            workers: 8,
            accept_bytes: 640,
            hard_bytes: 1024,
            timeout: 120,
            prompt_parts: true,
            tree: true,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Turn {
    pub agent: String,
    pub model: String,
    pub effort: String,
    /// AOP profile: sealed, edit, review, or host.
    pub profile: String,
    /// Allows `host`; refused otherwise.
    pub allow_host: bool,
    /// Directory AOP runs in for non-sealed profiles, such as the repository `edit` is bound to.
    pub workdir: Option<PathBuf>,
    /// Built-in harness tools, comma separated. Empty means none.
    pub tools: String,
    pub no_web: bool,
    pub timeout: u64,
    /// Upper bound on tool rounds in one turn.
    pub max_rounds: usize,
    /// Seconds a `[turn.commands]` program may run before it is stopped.
    pub command_timeout: u64,
    /// Send the view as blocks with one cache mark (`aop --prompt-parts`).
    pub prompt_parts: bool,
    /// Answer `zoom` and `date` calls. Off leaves the model with `commands` only.
    pub zoom: bool,
    /// Extra text tools: name to program. A reply line `name(ARG)` or `name ARG` runs
    /// `program PROFILE_DIR ARG` and returns its output.
    pub commands: BTreeMap<String, String>,
    /// Replaces the note sent with every message.
    pub tail_note: Option<String>,
    /// Send the chat view with every message. Off sends the message alone.
    pub view: bool,
    /// Send the chat word for word instead of the view, cut to summary lines past `limits.raw_high`.
    pub raw: bool,
    /// With `raw`: tool results longer than this are stubbed when their turn enters the history, and calls that long keep only their start.
    pub stub_chars: usize,
    /// Run turns as the harness runs on its own, in `workdir` (`aop --workdir --native-state`): its
    /// system prompt, CLAUDE.md, settings, memory, skills, default tools and session store. Needs
    /// `profile = "host"`. `system_prompt`, `instructions.md` and `tools` then apply to compactions only.
    pub native: bool,
    /// Watch the systemd units a turn's tools start (`Running as unit: NAME`) and send a message
    /// when each one stops.
    pub watch_units: bool,
    /// With `native`: once a turn ends, replace the history in endchat's prompt, as the turn's
    /// Claude Code session files keep it, with a one-line stub. Kept whole, each file would hold the
    /// whole prompt, growing the session store and repeating the chat in searches.
    pub stub_sessions: bool,
    /// Unfinished, and refused at load: tell the model each turn the effort it runs at and how to
    /// change it with `endchat effort`. Each change misses the prompt cache, so this needs a rule
    /// for when a change pays before it is turned on.
    pub effort_control: bool,
    /// With agent `claude`: Claude Code settings for every turn, passed to that run alone through
    /// `aop --claude-settings` and kept by its resumes. A native turn is a new Claude Code session,
    /// so anything that differs between sessions ahead of the history, such as a plugin a remote
    /// flag switches on, makes the turn write its whole history to the prompt cache again; settings
    /// here can hold such parts still.
    pub claude_settings: Option<serde_json::Value>,
    /// With a profile that makes a task worktree (not `sealed`, not `native`): the AOP task every
    /// turn runs in, so all turns work in one worktree, such as a benchmark lane's. Without it each
    /// turn is its own task.
    pub task: Option<String>,
}

impl Default for Turn {
    fn default() -> Self {
        Self {
            agent: "claude".into(),
            model: "sonnet".into(),
            effort: "medium".into(),
            profile: "sealed".into(),
            allow_host: false,
            workdir: None,
            tools: String::new(),
            no_web: true,
            timeout: 900,
            max_rounds: 40,
            command_timeout: 300,
            prompt_parts: true,
            zoom: true,
            commands: BTreeMap::new(),
            tail_note: None,
            view: true,
            raw: false,
            stub_chars: 1000,
            native: false,
            watch_units: false,
            stub_sessions: false,
            effort_control: false,
            claude_settings: None,
            task: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Limits {
    pub view_high: usize,
    pub view_low: usize,
    pub compaction_high: usize,
    pub compaction_low: usize,
    /// With `turn.raw`: bytes of raw history that start a cut to summary lines, and what the cut leaves.
    pub raw_high: usize,
    pub raw_low: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self { view_high: 128_000, view_low: 64_000, compaction_high: 32_000, compaction_low: 16_000, raw_high: 640_000, raw_low: 160_000 }
    }
}

/// Programs that decide, before a turn, whether the model is called, and, after a run, whether
/// its reply is kept. See `src/hooks.rs`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Hooks {
    pub gate: Option<PathBuf>,
    pub check: Option<PathBuf>,
    /// Runs a turn may make for drafts the check rejects, counting the first.
    pub tries: usize,
    /// Seconds each hook call may take.
    pub timeout: u64,
    /// Messages of recent history each hook call is given.
    pub history: usize,
}

impl Default for Hooks {
    fn default() -> Self {
        Self { gate: None, check: None, tries: 3, timeout: 30, history: 40 }
    }
}

impl Hooks {
    pub fn any(&self) -> bool {
        self.gate.is_some() || self.check.is_some()
    }
}

/// Pictures attached to user messages, shown to the model in raw profiles. See `src/images.rs`.
#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Images {
    /// Directories attachments are loaded from; none turns pictures off.
    pub dirs: Vec<PathBuf>,
    /// Pictures from before a turn's new messages that it still shows.
    pub recent: usize,
    /// The largest picture file shown.
    pub max_bytes: u64,
}

impl Default for Images {
    fn default() -> Self {
        // The API takes pictures up to 5 MB once base64-encoded.
        Self { dirs: Vec::new(), recent: 3, max_bytes: 3_750_000 }
    }
}

impl Images {
    pub fn on(&self) -> bool {
        !self.dirs.is_empty()
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default)]
pub struct Config {
    pub aop_bin: String,
    /// A file that replaces the built-in system prompt.
    pub system_prompt: Option<PathBuf>,
    pub compactor: Compactor,
    pub turn: Turn,
    pub limits: Limits,
    pub hooks: Hooks,
    pub images: Images,
}

impl Default for Config {
    fn default() -> Self {
        Self { aop_bin: "aop".into(), system_prompt: None, compactor: Compactor::default(), turn: Turn::default(), limits: Limits::default(), hooks: Hooks::default(), images: Images::default() }
    }
}

impl Config {
    pub fn load(dir: &Path) -> Result<Self> {
        let cfg: Config = match fs::read_to_string(dir.join("config.toml")) {
            Ok(s) => toml::from_str(&s).map_err(|e| Error::Msg(format!("config.toml: {e}")))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e.into()),
        };
        if cfg.turn.profile == "host" && !cfg.turn.allow_host {
            return msg("turn.profile = \"host\" needs turn.allow_host = true");
        }
        if cfg.turn.native && (cfg.turn.profile != "host" || cfg.turn.workdir.is_none()) {
            return msg("turn.native = true needs turn.profile = \"host\" and a turn.workdir");
        }
        if cfg.turn.claude_settings.as_ref().is_some_and(|s| !s.is_object() || cfg.turn.agent != "claude") {
            return msg("turn.claude_settings must be a table, and needs turn.agent = \"claude\"");
        }
        if cfg.turn.effort_control {
            // Unfinished: a turn at a different effort than the one before it misses the prompt
            // cache, so letting the model change it every turn needs a policy for when it pays.
            return msg("turn.effort_control is unfinished and turned off: changing effort between turns invalidates the prompt cache");
        }
        if cfg.hooks.tries == 0 || cfg.hooks.timeout == 0 {
            return msg("hooks.tries and hooks.timeout must be positive");
        }
        if cfg.hooks.tries == 0 || cfg.hooks.timeout == 0 {
            return msg("hooks.tries and hooks.timeout must be positive");
        }
        if cfg.images.on() && (!cfg.turn.raw || !cfg.turn.prompt_parts) {
            return msg("images.dirs needs turn.raw = true and turn.prompt_parts = true");
        }
        if !cfg.compactor.tree && !cfg.turn.raw {
            return msg("compactor.tree = false needs turn.raw = true");
        }
        if cfg.compactor.workers == 0 || cfg.limits.view_low >= cfg.limits.view_high || cfg.limits.compaction_low >= cfg.limits.compaction_high || cfg.limits.raw_low >= cfg.limits.raw_high {
            return msg("config: workers must be positive and each low mark below its high mark");
        }
        Ok(cfg)
    }
}

/// An opened profile directory. Holds the exclusive lock until dropped.
pub struct Profile {
    pub config: Config,
    _lock: File,
}

impl Profile {
    /// The directory of a named profile under `~/.endchat`, or a path when the name contains `/`.
    pub fn locate(name: &str) -> Result<PathBuf> {
        if name.contains('/') {
            return Ok(PathBuf::from(name));
        }
        let home = std::env::var_os("HOME").ok_or_else(|| Error::Msg("HOME is not set".into()))?;
        Ok(PathBuf::from(home).join(".endchat").join(name))
    }

    pub fn open(dir: &Path) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new().create(true).read(true).write(true).truncate(false).open(dir.join("lock"))?;
        flock(&lock, FlockOperation::NonBlockingLockExclusive).map_err(|_| Error::Locked)?;
        let config = Config::load(dir)?;
        Ok(Self { config, _lock: lock })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn second_open_is_locked_until_first_drops() {
        let d = tempfile::tempdir().unwrap();
        let first = Profile::open(d.path()).unwrap();
        assert!(matches!(Profile::open(d.path()), Err(Error::Locked)));
        drop(first);
        // A child another test is starting can hold the lock file for an instant, between fork and
        // exec, as every child inherits open descriptors until exec closes them.
        let reopened = (0..50).find_map(|_| Profile::open(d.path()).ok().or_else(|| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            None
        }));
        assert!(reopened.is_some(), "the lock was not released");
    }

    #[test]
    fn config_overrides_and_host_guard() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("config.toml"), "[compactor]\nmodel = \"x\"\n[turn]\nprofile = \"host\"\n").unwrap();
        assert!(Config::load(d.path()).is_err());
        fs::write(d.path().join("config.toml"), "[compactor]\nmodel = \"x\"\n[turn]\nprofile = \"host\"\nallow_host = true\n").unwrap();
        let c = Config::load(d.path()).unwrap();
        assert_eq!((c.compactor.model.as_str(), c.compactor.workers), ("x", 8));
        fs::write(d.path().join("config.toml"), "[turn]\neffort_control = true\n").unwrap();
        assert!(Config::load(d.path()).unwrap_err().to_string().contains("unfinished"), "effort control is off until it has a cache policy");
        fs::write(d.path().join("config.toml"), "[images]\ndirs = [\"/x\"]\n").unwrap();
        assert!(Config::load(d.path()).unwrap_err().to_string().contains("turn.raw"), "pictures are shown only in raw prompts");
    }
}

//! The player registry: `players.toml` read into typed specs.

use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

/// The players that ship with Castable.
pub const BUILT_IN: &str = include_str!("../players.toml");

/// How the receiver talks to a running player. Each variant is one protocol
/// module; every player that speaks it needs only a TOML entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Control {
    /// mpv's JSON IPC socket (mpv, IINA, and other mpv front-ends).
    MpvIpc,
    /// VLC's web remote.
    VlcHttp,
    /// Start and stop only.
    Launch,
}

impl Control {
    /// Whether play, pause and seek reach the player.
    pub fn is_full(self) -> bool {
        !matches!(self, Control::Launch)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    Macos,
    Linux,
    Windows,
}

impl Platform {
    pub fn current() -> Option<Platform> {
        match std::env::consts::OS {
            "macos" => Some(Platform::Macos),
            "linux" => Some(Platform::Linux),
            "windows" => Some(Platform::Windows),
            _ => None,
        }
    }
}

/// Where a player is recommended: `recommended = true`, or `recommended = ["macos"]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Recommended {
    Everywhere(bool),
    On(Vec<Platform>),
}

impl Default for Recommended {
    fn default() -> Self {
        Recommended::Everywhere(false)
    }
}

/// One argument, or a group that is kept or dropped as a whole.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(untagged)]
pub enum Arg {
    One(String),
    Group(Vec<String>),
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlayerSpec {
    pub description: String,
    /// Candidates: the first that exists is used.
    pub program: Vec<String>,
    pub args: Vec<Arg>,
    pub control: Control,
    #[serde(default)]
    pub platforms: Vec<Platform>,
    /// Shown first and marked "recommended" in the setup wizard: everywhere, or on some platforms.
    #[serde(default)]
    pub recommended: Recommended,
    /// How to install it, per platform: a command, or where to download it.
    #[serde(default)]
    pub install: BTreeMap<Platform, String>,
    /// A note shown beside `install` on that platform (e.g. who publishes the package).
    #[serde(default)]
    pub install_note: BTreeMap<Platform, String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    players: BTreeMap<String, PlayerSpec>,
}

/// Values for the placeholders of one cast. A missing key means "no value".
pub type Vars = HashMap<&'static str, String>;

impl PlayerSpec {
    /// A launch-only player from a command line such as
    /// `open -a "QuickTime Player" {url}`; without `{url}`, the URL goes last.
    pub fn from_command_line(line: &str) -> Result<PlayerSpec, String> {
        let mut words = split(line)?;
        if words.is_empty() {
            return Err("the player command is empty".into());
        }
        if !words.iter().any(|w| w.contains("{url}")) {
            words.push("{url}".into());
        }
        let program = words.remove(0);
        let spec = PlayerSpec {
            description: format!("command: {line}"),
            program: vec![program],
            args: words.into_iter().map(Arg::One).collect(),
            control: Control::Launch,
            platforms: vec![],
            recommended: Recommended::default(),
            install: BTreeMap::new(),
            install_note: BTreeMap::new(),
        };
        spec.check("command")?;
        Ok(spec)
    }

    pub fn runs_here(&self) -> bool {
        self.platforms.is_empty() || Platform::current().is_some_and(|p| self.platforms.contains(&p))
    }

    /// Whether the setup wizard lists it first, marked "recommended", on this computer.
    pub fn recommended_here(&self) -> bool {
        match &self.recommended {
            Recommended::Everywhere(yes) => *yes,
            Recommended::On(platforms) => Platform::current().is_some_and(|p| platforms.contains(&p)),
        }
    }

    /// How to install it on this computer, if the registry says.
    pub fn install_here(&self) -> Option<&str> {
        Platform::current().and_then(|p| self.install.get(&p)).map(String::as_str)
    }

    /// The note beside `install` on this computer, if any.
    pub fn install_note_here(&self) -> Option<&str> {
        Platform::current().and_then(|p| self.install_note.get(&p)).map(String::as_str)
    }

    /// The program to start: the first candidate that exists (an absolute
    /// path on disk, or a bare name found on PATH).
    pub fn resolve_program(&self) -> Option<PathBuf> {
        self.program.iter().find_map(|p| which(p))
    }

    /// The argument list for one cast. An argument (or group) whose
    /// placeholder has no value is left out.
    pub fn expand_args(&self, vars: &Vars) -> Vec<String> {
        self.args
            .iter()
            .flat_map(|arg| {
                let words: &[String] = match arg {
                    Arg::One(w) => std::slice::from_ref(w),
                    Arg::Group(ws) => ws,
                };
                // `{header}`: the argument (or group) once per header.
                if words.iter().any(|w| placeholders(w).any(|p| p == EACH_HEADER)) {
                    let all = vars.get(EACH_HEADER).map(String::as_str).unwrap_or_default();
                    return all
                        .lines()
                        .filter(|h| !h.is_empty())
                        .flat_map(|h| {
                            let mut one = vars.clone();
                            one.insert(EACH_HEADER, h.to_owned());
                            words.iter().map(|w| fill(w, &one)).collect::<Option<Vec<String>>>().unwrap_or_default()
                        })
                        .collect();
                }
                let filled: Option<Vec<String>> = words.iter().map(|w| fill(w, vars)).collect();
                filled.unwrap_or_default()
            })
            .collect()
    }

    /// Checks a spec when it is loaded, so a typo fails early with its name.
    fn check(&self, name: &str) -> Result<(), String> {
        if self.program.is_empty() {
            return Err(format!("player {name}: `program` is empty"));
        }
        let all: Vec<&String> = self
            .args
            .iter()
            .flat_map(|a| match a {
                Arg::One(w) => vec![w],
                Arg::Group(ws) => ws.iter().collect(),
            })
            .collect();
        for w in &all {
            for p in placeholders(w) {
                if !KNOWN.contains(&p) {
                    return Err(format!("player {name}: unknown placeholder {{{p}}} in {w:?}"));
                }
            }
        }
        if !all.iter().any(|w| w.contains("{url}")) {
            return Err(format!("player {name}: no argument contains {{url}}"));
        }
        let needs: &[&str] = match self.control {
            Control::MpvIpc => &["ipc"],
            Control::VlcHttp => &["port", "password"],
            Control::Launch => &[],
        };
        for n in needs {
            if !all.iter().any(|w| placeholders(w).any(|p| p == *n)) {
                return Err(format!("player {name}: control {:?} needs {{{n}}} in its args", self.control));
            }
        }
        Ok(())
    }
}

/// Splits a command line into words, keeping "double" or 'single' quoted parts together.
/// Splits a player command line like a POSIX shell (quotes, escapes). On
/// Windows, put paths in single quotes so their backslashes stay as they are.
fn split(line: &str) -> Result<Vec<String>, String> {
    shell_words::split(line).map_err(|e| format!("player command {line:?}: {e}"))
}

const KNOWN: &[&str] =
    &["url", "title", "referer", "user_agent", "header", "headers", "font", "ipc", "port", "password", "mpv_ytdl"];

/// `{header}` holds every header, one per line; an argument using it is repeated per header.
pub const EACH_HEADER: &str = "header";

fn placeholders(word: &str) -> impl Iterator<Item = &str> {
    word.split('{').skip(1).filter_map(|rest| rest.split_once('}').map(|(name, _)| name))
}

/// Fills every placeholder in `word`; `None` if one has no value.
fn fill(word: &str, vars: &Vars) -> Option<String> {
    let mut out = word.to_string();
    for p in placeholders(word) {
        let v = vars.get(p).filter(|v| !v.is_empty())?;
        out = out.replace(&format!("{{{p}}}"), v);
    }
    Some(out)
}

/// A program's path: an absolute path that exists, or a name found on PATH
/// (with .exe and friends on Windows).
fn which(program: &str) -> Option<PathBuf> {
    which::which(program).ok()
}

/// All known players: the built-in list, then each file in `extra` (later
/// entries replace earlier ones with the same name).
#[derive(Debug, Clone, Default)]
pub struct Registry {
    pub players: BTreeMap<String, PlayerSpec>,
}

impl Registry {
    pub fn built_in() -> Registry {
        let mut r = Registry::default();
        r.merge_str(BUILT_IN, "built-in players.toml").expect("the built-in players.toml is valid");
        r
    }

    /// The built-in list plus the user's file ([`user_file`]), if present.
    pub fn load() -> Result<Registry, String> {
        let mut r = Registry::built_in();
        if let Some(path) = user_file().filter(|p| p.exists()) {
            let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            r.merge_str(&text, &path.display().to_string())?;
        }
        Ok(r)
    }

    pub fn merge_str(&mut self, toml_text: &str, source: &str) -> Result<(), String> {
        let file: File = toml::from_str(toml_text).map_err(|e| format!("{source}: {e}"))?;
        for (name, spec) in file.players {
            spec.check(&name).map_err(|e| format!("{source}: {e}"))?;
            self.players.insert(name, spec);
        }
        Ok(())
    }

    pub fn get(&self, name: &str) -> Option<&PlayerSpec> {
        self.players.get(name)
    }
}

/// `$CASTABLE_PLAYERS`, else `players.toml` in Castable's config folder.
pub fn user_file() -> Option<PathBuf> {
    std::env::var_os("CASTABLE_PLAYERS")
        .map(PathBuf::from)
        .or_else(|| Some(crate::settings::config_dir()?.join("players.toml")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_built_in_list_is_valid() {
        let r = Registry::built_in();
        for name in ["mpv", "iina", "vlc", "quicktime", "ffplay", "browser"] {
            assert!(r.get(name).is_some(), "missing {name}");
        }
        assert_eq!(r.get("iina").unwrap().control, Control::MpvIpc);
    }

    #[test]
    fn missing_values_drop_their_argument_or_group() {
        let spec = Registry::built_in().get("ffplay").unwrap().clone();
        let mut vars = Vars::new();
        vars.insert("url", "https://media.example.com/a.mp4".into());
        assert_eq!(spec.expand_args(&vars), ["-autoexit", "https://media.example.com/a.mp4"]);
        vars.insert("title", "Episode 1".into());
        assert_eq!(
            spec.expand_args(&vars),
            ["-autoexit", "-window_title", "Episode 1", "https://media.example.com/a.mp4"]
        );
    }

    #[test]
    fn a_user_file_adds_and_replaces_players() {
        let mut r = Registry::built_in();
        r.merge_str(
            r#"
            [players.mpv]
            description = "mpv, fullscreen"
            program = ["mpv"]
            args = ["--fs", "--input-ipc-server={ipc}", "{url}"]
            control = "mpv-ipc"

            [players.potplayer]
            description = "PotPlayer"
            program = ['C:\Program Files\DAUM\PotPlayer\PotPlayerMini64.exe']
            args = ["{url}"]
            control = "launch"
            platforms = ["windows"]
            "#,
            "test",
        )
        .unwrap();
        assert_eq!(r.get("mpv").unwrap().description, "mpv, fullscreen");
        assert!(r.get("potplayer").is_some());
    }

    #[test]
    fn recommended_is_true_or_a_list_of_platforms() {
        let mut r = Registry::built_in();
        r.merge_str(
            r#"
            [players.everywhere]
            description = "x"
            program = ["x"]
            args = ["{url}"]
            control = "launch"
            recommended = true

            [players.nowhere]
            description = "x"
            program = ["x"]
            args = ["{url}"]
            control = "launch"
            recommended = []
            "#,
            "test",
        )
        .unwrap();
        assert!(r.get("everywhere").unwrap().recommended_here());
        assert!(!r.get("nowhere").unwrap().recommended_here());
        assert!(!r.get("vlc").unwrap().recommended_here(), "not set means not recommended");
        // The built-in list: IINA on macOS, mpv elsewhere; exactly one per platform.
        let here: Vec<&str> = r
            .players
            .iter()
            .filter(|(n, s)| s.recommended_here() && !["everywhere"].contains(&n.as_str()))
            .map(|(n, _)| n.as_str())
            .collect();
        let expected: &[&str] = match Platform::current() {
            Some(Platform::Macos) => &["iina"],
            Some(_) => &["mpv"],
            None => &[],
        };
        assert_eq!(here, expected);
    }

    #[test]
    fn a_command_line_becomes_a_launch_player() {
        let spec = PlayerSpec::from_command_line(r#"open -a "QuickTime Player""#).unwrap();
        assert_eq!(spec.program, ["open"]);
        let mut vars = Vars::new();
        vars.insert("url", "https://media.example.com/a.mp4".into());
        assert_eq!(spec.expand_args(&vars), ["-a", "QuickTime Player", "https://media.example.com/a.mp4"]);
        assert_eq!(split("ffplay  -autoexit {url}").unwrap(), ["ffplay", "-autoexit", "{url}"]);
        assert!(split(r#"open "unclosed"#).is_err());
    }

    #[test]
    fn mistakes_are_reported_with_the_player_name() {
        let mut r = Registry::default();
        let bad = |t: &str| Registry::default().merge_str(t, "f").unwrap_err();
        assert!(bad(r#"[players.x]
description = "x"
program = ["x"]
args = ["{urll}"]
control = "launch""#)
        .contains("unknown placeholder {urll}"));
        assert!(bad(r#"[players.x]
description = "x"
program = ["x"]
args = ["{url}"]
control = "mpv-ipc""#)
        .contains("needs {ipc}"));
        assert!(bad(r#"[players.x]
description = "x"
program = ["x"]
args = ["{url}"]
control = "telepathy""#)
        .contains("unknown variant"));
        assert!(r.merge_str("[players]", "empty").is_ok());
    }
}

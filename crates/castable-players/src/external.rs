//! One `Player` for every registry entry: starts the program with its args,
//! and hands control to the entry's protocol.

use crate::process::{report_spawn_error, OnExit, Proc};
use crate::spec::{Control, PlayerSpec, Vars};
use crate::{mpv, vlc};
use castable_net::{CastError, ErrorCode, Gen, Handle, MediaDescriptor, Player, PlayerCommand, PlayerEvent};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

static NEXT_MPV_SOCKET: AtomicU64 = AtomicU64::new(0);

fn new_mpv_endpoint() -> Option<PathBuf> {
    // An incumbent and staged player may share the same cast generation.
    // The private directory already separates receiver processes on Unix.
    let id = NEXT_MPV_SOCKET.fetch_add(1, Ordering::Relaxed);
    mpv::endpoint(&format!("{id:x}"))
}

pub(crate) type EventSink = Arc<dyn Fn(PlayerEvent) + Send + Sync>;

pub struct External {
    name: String,
    spec: PlayerSpec,
    program: PathBuf,
    emit: EventSink,
    trace_child_output: bool,
    proc: Option<Proc>,
    /// `{font}`: the font for on-screen text and subtitles, if set.
    font: Option<String>,
    /// The cast loaded, if any.
    gen: Option<Gen>,
    /// Commands for the running player's control protocol (never `Load`).
    ctl: Option<UnboundedSender<PlayerCommand>>,
    /// The running mpv's IPC socket, removed on close.
    socket: Option<PathBuf>,
    /// The mpv-ipc conversation: on close it tells the player to quit, then ends.
    session: Option<tokio::task::JoinHandle<()>>,
    warned: bool,
}

impl External {
    pub fn new(name: &str, spec: PlayerSpec, handle: Handle) -> Result<Self, CastError> {
        Self::build(name, spec, Arc::new(move |event| handle.player_event(event)), true)
    }

    /// Observes the same typed events as the receiver's default event path.
    /// The callback may run concurrently on the process watcher and control
    /// session. Keep it short and use the attempt identity when forwarding events.
    /// Invalidate the attempt before closing the player. A pending control
    /// request can still deliver an event after `Player::close` returns.
    /// Child output is private to diagnosis and load failures contain only the error code.
    pub fn with_event_sink(
        name: &str,
        spec: PlayerSpec,
        emit: impl Fn(PlayerEvent) + Send + Sync + 'static,
    ) -> Result<Self, CastError> {
        let emit = Arc::new(move |mut event| {
            if let PlayerEvent::LoadFailed { error, .. } = &mut event {
                error.detail = None;
            }
            emit(event);
        });
        Self::build(name, spec, emit, false)
    }

    fn build(name: &str, spec: PlayerSpec, emit: EventSink, trace_child_output: bool) -> Result<Self, CastError> {
        if !spec.runs_here() {
            let os = std::env::consts::OS;
            return Err(CastError::with_detail(
                ErrorCode::PlayerNotForThisOs,
                format!("{name} isn't available on {os}"),
            ));
        }
        let program = spec.resolve_program().ok_or_else(|| {
            CastError::with_detail(ErrorCode::PlayerMissing, format!("{name}: none of {:?} is installed", spec.program))
        })?;
        Ok(Self {
            name: name.into(),
            spec,
            program,
            emit,
            trace_child_output,
            proc: None,
            font: None,
            gen: None,
            ctl: None,
            socket: None,
            session: None,
            warned: false,
        })
    }

    /// Sets `{font}` (see `Settings::font`).
    pub fn with_font(mut self, font: Option<String>) -> Self {
        self.font = font;
        self
    }

    pub fn control(&self) -> Control {
        self.spec.control
    }

    fn send(&mut self, ctl: PlayerCommand) {
        match &self.ctl {
            Some(tx) => {
                let _ = tx.send(ctl);
            }
            None if !self.warned && self.spec.control == Control::Launch => {
                self.warned = true;
                tracing::warn!(target: "player", player = %self.name, "this player can't be controlled: play, pause and seek do nothing");
            }
            None => {}
        }
    }

    fn load(&mut self, gen: Gen, media: &MediaDescriptor) {
        let mut vars = media_vars(media);
        if let Some(font) = &self.font {
            vars.insert("font", font.clone());
        }
        let remote = vlc::Remote::new();
        let mut socket = None;
        match self.spec.control {
            Control::MpvIpc => {
                // No private folder for the socket: refuse rather than put it where others could reach it.
                let Some(path) = new_mpv_endpoint() else {
                    let error =
                        CastError::with_detail(ErrorCode::Io, "no private folder for the player's control socket");
                    tracing::error!(target: "player", code = %error.code.id(), error = error.code.name(), player = %self.name, "can't control the player: no private folder for its socket (check XDG_RUNTIME_DIR and the temp folder)");
                    return (self.emit)(PlayerEvent::LoadFailed { gen, error });
                };
                vars.insert("ipc", path.display().to_string());
                self.socket = Some(path.clone());
                socket = Some(path);
            }
            Control::VlcHttp => {
                vars.insert("port", remote.port.to_string());
                vars.insert("password", remote.password.clone());
            }
            Control::Launch => {}
        }
        let args = self.spec.expand_args(&vars);
        tracing::debug!(target: "player", player = %self.name, program = %self.program.display(), "launch");
        let mut cmd = tokio::process::Command::new(&self.program);
        cmd.args(&args);
        let on_exit = match self.spec.control {
            // `open -a ...` and similar return at once while the app plays on.
            Control::Launch => OnExit::Launcher { grace: Duration::from_secs(3) },
            // The IPC session reports the close (`iina-cli` exits at once; IINA plays on).
            Control::MpvIpc => OnExit::Socket {
                mpv: self
                    .program
                    .file_stem()
                    .and_then(|stem| stem.to_str())
                    .is_some_and(|stem| stem.eq_ignore_ascii_case("mpv")),
            },
            Control::VlcHttp => OnExit::ClosedOrFailed,
        };
        let proc = match Proc::spawn(cmd, gen, self.emit.clone(), on_exit, self.trace_child_output) {
            Ok(p) => p,
            Err(e) => return report_spawn_error(&self.emit, gen, &self.name, e),
        };
        let tail = proc.tail();
        self.proc = Some(proc);
        self.gen = Some(gen);
        let emit = self.emit.clone();
        match self.spec.control {
            Control::MpvIpc => {
                let (tx, rx) = unbounded_channel();
                self.ctl = Some(tx);
                self.session = Some(tokio::spawn(mpv::session_with_events(
                    gen,
                    socket.expect("set above for mpv-ipc"),
                    rx,
                    emit,
                    tail,
                )));
            }
            Control::VlcHttp => {
                let (tx, rx) = unbounded_channel();
                self.ctl = Some(tx);
                tokio::spawn(vlc::session(gen, remote, rx, emit, tail));
            }
            Control::Launch => emit(PlayerEvent::Loaded { gen, duration: None }),
        }
    }
}

/// The placeholders a cast fills from its media.
fn media_vars(media: &MediaDescriptor) -> Vars {
    let mut vars = Vars::new();
    vars.insert("url", media.url.clone());
    if media.format() == Some("hls") {
        vars.insert("mpv_ytdl", "no".into());
    }
    // Always a readable title: the sender's, else the decoded file name, so
    // a player never shows "%E5%90%8E%E4%BC%9A.mp4".
    vars.insert("title", media.display_title());
    let header = |name: &str| media.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone());
    if let Some(r) = header("Referer") {
        vars.insert("referer", r);
    }
    if let Some(a) = header("User-Agent") {
        vars.insert("user_agent", a);
    }
    // A header with a line break would smuggle more headers in: left out.
    let all: Vec<String> =
        media.headers.iter().filter(|(k, v)| crate::header_is_safe(k, v)).map(|(k, v)| format!("{k}: {v}")).collect();
    if !all.is_empty() {
        vars.insert("headers", all.join(","));
        vars.insert(crate::spec::EACH_HEADER, all.join("\n"));
    }
    vars
}

impl Player for External {
    async fn apply(&mut self, command: PlayerCommand) {
        match command {
            PlayerCommand::Load { gen, media } => {
                self.close().await;
                self.load(gen, &media);
            }
            // A launch-only player has nothing to pause: Stop closes it, and
            // says so, so that a later Play opens it again.
            PlayerCommand::Stop if self.spec.control == Control::Launch => {
                self.close().await;
                if let Some(gen) = self.gen.take() {
                    (self.emit)(PlayerEvent::Closed { gen });
                }
            }
            // This player was started for the one cast, which is over: its process and window go too.
            PlayerCommand::Close => self.close().await,
            other => self.send(other),
        }
    }

    async fn close(&mut self) {
        // The control channel first: dropping it tells the mpv-ipc session this
        // cast is over, so the socket ending when the process dies below isn't
        // reported as the player closing (the kill waits 100ms, long enough
        // for the session to see the EOF first if the process went first).
        // The session sends `quit` on the channel closing, which is what
        // closes a player whose window isn't the process (IINA). Bounded, as
        // the player may be gone already.
        self.ctl = None;
        if let Some(p) = self.proc.take() {
            p.kill().await;
        }
        if let Some(session) = self.session.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), session).await;
        }
        // mpv is killed, so it can't remove its socket.
        if let Some(socket) = self.socket.take() {
            let _ = std::fs::remove_file(socket);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_and_incumbent_players_get_different_mpv_endpoints() {
        assert_ne!(new_mpv_endpoint().unwrap(), new_mpv_endpoint().unwrap());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn custom_event_sink_receives_external_process_exit() {
        for exit in [0, 7] {
            let command = match exit {
                0 => "sh -c 'exit 0' {url}",
                _ => "sh -c 'echo HTTP error 403 Forbidden https://media.example.com/a.mp4?token=example >&2; exit 7' {url}",
            };
            let mut spec = PlayerSpec::from_command_line(command).unwrap();
            spec.control = Control::VlcHttp;
            let (events, mut received) = unbounded_channel();
            let mut player = External::with_event_sink("ExampleCast", spec, move |event| {
                let _ = events.send(event);
            })
            .unwrap();
            let gen = Gen(12);
            player
                .apply(PlayerCommand::Load { gen, media: MediaDescriptor::video("https://media.example.com/a.mp4") })
                .await;
            let event = tokio::time::timeout(Duration::from_secs(5), received.recv()).await.unwrap().unwrap();
            assert_eq!(event.gen(), gen);
            match event {
                PlayerEvent::Closed { .. } if exit == 0 => {}
                PlayerEvent::LoadFailed { error, .. } if exit == 7 => {
                    assert_eq!(error.code, ErrorCode::Forbidden);
                    assert!(error.detail.is_none());
                }
                unexpected => panic!("unexpected event for exit {exit}: {unexpected:?}"),
            }
            player.close().await;
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_cancelled_load_leaves_no_player_process() {
        let pid_file = std::env::temp_dir().join(format!("castable-test-{}.pid", uuid::Uuid::new_v4().simple()));
        let command = format!("sh -c 'echo $$ > {}; exec sleep 60' {{url}}", pid_file.display());
        let mut spec = PlayerSpec::from_command_line(&command).unwrap();
        spec.control = Control::VlcHttp;
        let mut player = External::with_event_sink("ExampleCast", spec, |_| {}).unwrap();
        let media = MediaDescriptor::video("https://media.example.com/a.mp4");
        player.apply(PlayerCommand::Load { gen: Gen(1), media }).await;
        let pid = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match std::fs::read_to_string(&pid_file) {
                    Ok(pid) if pid.ends_with('\n') => break pid.trim().to_owned(),
                    _ => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .unwrap();
        let running = || std::process::Command::new("kill").args(["-0", &pid]).output().unwrap().status.success();
        assert!(running());
        // What the session sends for a Stop while loading.
        player.apply(PlayerCommand::Stop).await;
        player.apply(PlayerCommand::Close).await;
        assert!(!running(), "the player outlived the load it was started for");
        let _ = std::fs::remove_file(pid_file);
    }

    #[test]
    fn media_fills_its_placeholders() {
        let mut m = MediaDescriptor::video("https://media.example.com/a.m3u8");
        m.title = Some("Sample Movie".into());
        m.headers.insert("Referer".into(), "https://media.example.com/".into());
        let v = media_vars(&m);
        assert_eq!(v["url"], "https://media.example.com/a.m3u8");
        assert_eq!(v["title"], "Sample Movie");
        assert_eq!(v["mpv_ytdl"], "no");
        assert!(!media_vars(&MediaDescriptor::video("https://media.example.com/watch")).contains_key("mpv_ytdl"));
        assert_eq!(v["referer"], "https://media.example.com/");
        assert_eq!(v["headers"], "Referer: https://media.example.com/");
        assert!(!v.contains_key("user_agent"));
    }

    #[test]
    fn mpv_gets_each_header_as_its_own_argument() {
        let mut m = MediaDescriptor::video("https://media.example.com/a.m3u8");
        m.headers.insert("Referer".into(), "https://media.example.com/".into());
        m.headers.insert("User-Agent".into(), "Mozilla/5.0 (KHTML, like Gecko) ExampleCast/1.0".into());
        m.headers.insert("X-Bad".into(), "a\r\nHost: elsewhere".into());
        let mpv = crate::spec::Registry::built_in().get("mpv").unwrap().clone();
        let mut vars = media_vars(&m);
        vars.insert("ipc", "/run/castable/mpv.sock".into());
        let args = mpv.expand_args(&vars);
        assert!(args.iter().any(|arg| arg == "--ytdl=no"));
        let headers: Vec<&String> = args.iter().filter(|a| a.starts_with("--http-header-fields-append=")).collect();
        assert_eq!(
            headers,
            [
                "--http-header-fields-append=Referer: https://media.example.com/",
                "--http-header-fields-append=User-Agent: Mozilla/5.0 (KHTML, like Gecko) ExampleCast/1.0",
            ]
        );
        assert_eq!(
            &args[args.len() - 2..],
            ["--", "https://media.example.com/a.m3u8"],
            "the URL can't be read as an option"
        );
    }
}

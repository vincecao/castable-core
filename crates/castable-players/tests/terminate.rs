//! A service manager stops the receiver with SIGTERM. The player it started must not play on.
#![cfg(unix)]

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn wait_for<T>(what: &str, mut ready: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if let Some(value) = ready() {
            return value;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("no {what} within 20 s");
}

fn alive(pid: &str) -> bool {
    Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().unwrap().success()
}

fn cast(port: u16) -> Option<()> {
    let body = "<s:Envelope xmlns:s=\"http://schemas.xmlsoap.org/soap/envelope/\"><s:Body><u:SetAVTransportURI xmlns:u=\"urn:schemas-upnp-org:service:AVTransport:1\"><InstanceID>0</InstanceID><CurrentURI>https://media.example.com/a.mp4</CurrentURI><CurrentURIMetaData></CurrentURIMetaData></u:SetAVTransportURI></s:Body></s:Envelope>";
    let mut stream = TcpStream::connect(("127.0.0.1", port)).ok()?;
    write!(
        stream,
        "POST /ctl/avt HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\nSOAPACTION: \"urn:schemas-upnp-org:service:AVTransport:1#SetAVTransportURI\"\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).ok()?;
    answer.starts_with("HTTP/1.1 200").then_some(())
}

fn player_pid(file: &Path) -> Option<String> {
    std::fs::read_to_string(file).ok().filter(|pid| pid.ends_with('\n')).map(|pid| pid.trim().to_owned())
}

#[test]
fn sigterm_closes_the_player() {
    let dir = std::env::temp_dir().join(format!("castable-terminate-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let pid_file = dir.join("player.pid");
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let mut receiver = Command::new(env!("CARGO_BIN_EXE_castable-receiver"))
        .args(["--name", "Castable Test", "--no-log-file", "--port", &port.to_string(), "--player"])
        .arg(format!("sh -c 'echo $$ > {}; exec sleep 60' {{url}}", pid_file.display()))
        .env("CASTABLE_CONFIG", dir.join("config.toml"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    wait_for("receiver", || cast(port));
    let player = wait_for("player", || player_pid(&pid_file));
    assert!(alive(&player));

    assert!(Command::new("kill").arg(receiver.id().to_string()).status().unwrap().success());
    let status = wait_for("exit", || receiver.try_wait().unwrap());
    let survived = alive(&player);
    let _ = Command::new("kill").arg(&player).stderr(Stdio::null()).status();
    let _ = std::fs::remove_dir_all(dir);
    assert!(!survived, "the player outlived its receiver");
    assert!(status.success(), "an ordinary stop: {status}");
}

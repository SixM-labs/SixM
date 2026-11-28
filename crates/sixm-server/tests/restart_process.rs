//! The executable replays startup configuration and retains its console after a restart.

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use common::{Fixture, manifest};

const TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn restart_countdown_dispatches_the_chat_contract() {
    let fx = Fixture::new();
    fx.add_resource(
        "chat",
        &manifest(&["server.lua"], &[], &[]),
        &[(
            "server.lua",
            r"
            local messages = {}
            AddEventHandler('chatMessage', function(player, author, message)
                assert(player == 0 and author == 'Server')
                messages[#messages + 1] = message
            end)
            exports('messages', function() return table.concat(messages, '|') end)
            ",
        )],
    );
    fx.server.execute("ensure chat");
    fx.server.execute("schedule_restart 5");
    let now = Instant::now();
    fx.server.tick(now);
    assert!(!fx.server.restart_requested());
    fx.server.tick(now + Duration::from_secs(5));
    assert!(fx.server.restart_requested());
    assert_eq!(
        fx.text("chat", "messages"),
        "Server restarting in 5 seconds|Server restarting now"
    );
}

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        if self.0.try_wait().ok().flatten().is_none() {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
}

fn wait_for(lines: &Receiver<String>, marker: &str) {
    let deadline = Instant::now() + TIMEOUT;
    let mut seen = Vec::new();
    loop {
        let line = lines
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|error| panic!("waiting for {marker:?}: {error}; saw {seen:?}"));
        if line.contains(marker) {
            return;
        }
        seen.push(line);
    }
}

#[test]
fn scheduled_restart_reloads_configuration_and_keeps_console_input() {
    let dir = tempfile::tempdir().expect("server directory");
    let config = dir.path().join("server.cfg");
    let settings =
        "endpoint_add_udp 127.0.0.1:0\nset sv_httpEnabled false\nset sixm_identityFile \"\"\n";
    fs::write(&config, format!("{settings}say first startup\n")).expect("write startup config");
    let mut process = Process(
        Command::new(env!("CARGO_BIN_EXE_sixm-server"))
            .current_dir(dir.path())
            .env("RUST_LOG", "info")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start server executable"),
    );
    let stdout = process.0.stdout.take().expect("piped output");
    let (output, lines) = mpsc::channel();
    let log_reader = thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if output.send(line).is_err() {
                break;
            }
        }
    });

    wait_for(&lines, "Console: first startup");
    wait_for(&lines, "Listening on");
    fs::write(&config, format!("{settings}say second startup\n")).expect("change startup config");
    let mut console = process.0.stdin.take().expect("piped console");
    writeln!(console, "schedule_restart 1").expect("schedule via stdin");
    wait_for(&lines, "Server restarting now");
    wait_for(&lines, "Server stopped");
    wait_for(&lines, "Console: second startup");
    wait_for(&lines, "Listening on");

    writeln!(console, "quit").expect("quit via the original stdin pipe");
    wait_for(&lines, "Server stopped");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        if let Some(status) = process.0.try_wait().expect("poll server process") {
            assert!(status.success(), "unexpected server exit: {status}");
            break;
        }
        assert!(Instant::now() < deadline, "server did not exit");
        thread::sleep(Duration::from_millis(10));
    }
    log_reader.join().expect("console log reader");
}

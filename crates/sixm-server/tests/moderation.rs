//! Moderation over real, certificate-authenticated client connections.

mod common;

use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::net::{STEP, TIMEOUT};
use common::{Fixture, manifest};
use sixm_core::{Host, Value};
use sixm_net::{ClientEvent, Identity, NetClient, NetError};
use sixm_server::Input;

const PROBE: &str = r"
    local attempts = 0
    local license
    AddEventHandler('playerConnecting', function()
        attempts = attempts + 1
        license = GetPlayerIdentifierByType(source, 'license')
    end)
    exports('attempts', function() return attempts end)
    exports('license', function() return license end)
";

struct Harness {
    fx: Fixture,
    addr: SocketAddr,
    input: Receiver<Input>,
}

impl Harness {
    fn new(store: &Path, allowlist_enabled: bool) -> Self {
        let fx = Fixture::new();
        fx.server.execute_words(&[
            "set".to_owned(),
            "sixm_moderationPath".to_owned(),
            store.to_string_lossy().into_owned(),
        ]);
        if allowlist_enabled {
            fx.server.execute("set sv_allowlistEnabled true");
        }
        fx.add_resource(
            "probe",
            &manifest(&["probe.lua"], &[], &[]),
            &[("probe.lua", PROBE)],
        );
        fx.server.execute("ensure probe");
        fx.server.execute("endpoint_add_udp 127.0.0.1:0");
        let (sender, input) = mpsc::channel();
        let addr = fx.server.start_network(sender).expect("listen on loopback");
        Self { fx, addr, input }
    }

    fn pump(&self) {
        while let Ok(input) = self.input.try_recv() {
            self.fx.server.handle(input);
        }
        self.fx.server.tick(Instant::now());
    }

    fn connect(&self, name: &str, identity: &Identity) -> Result<NetClient, NetError> {
        let (addr, name, identity) = (self.addr, name.to_owned(), identity.clone());
        let handshake = thread::spawn(move || NetClient::connect(addr, &name, &identity, TIMEOUT));
        while !handshake.is_finished() {
            self.pump();
            thread::sleep(STEP);
        }
        handshake.join().expect("client handshake thread")
    }

    fn admit(&self, name: &str, identity: &Identity) -> NetClient {
        let player = self.connect(name, identity).expect("admitted client");
        assert_eq!(
            self.fx.text("probe", "license"),
            format!("license:{}", player.fingerprint()),
            "the script must see the verified identity during playerConnecting"
        );
        player
    }

    fn reject(&self, identity: &Identity, expected_reason: &str) {
        let before = self.call("probe", "attempts", &[]);
        match self.connect("Rejected", identity) {
            Err(NetError::Rejected(reason)) => assert!(
                reason.to_lowercase().contains(expected_reason),
                "expected {expected_reason:?} in rejection, got {reason:?}"
            ),
            Err(other) => panic!("expected a moderation rejection, got {other}"),
            Ok(_) => panic!("the connection should be rejected"),
        }
        assert_eq!(
            self.call("probe", "attempts", &[]),
            before,
            "moderation must reject before dispatching playerConnecting"
        );
    }

    fn expect_kick(&self, player: &NetClient, expected_reason: &str) {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            self.pump();
            match player.recv_timeout(STEP) {
                Some(ClientEvent::Kicked { reason }) => {
                    assert!(reason.contains(expected_reason), "kick reason: {reason}");
                    return;
                }
                Some(ClientEvent::Disconnected { reason }) => {
                    panic!("the server disconnected without a kick: {reason}");
                }
                _ => {}
            }
            assert!(Instant::now() < deadline, "timed out waiting for kick");
        }
    }

    fn call(&self, resource: &str, export: &str, args: &[Value]) -> Vec<Value> {
        self.fx
            .manager()
            .call_export(resource, export, args, None)
            .unwrap_or_else(|err| panic!("{resource}.{export} failed: {err}"))
    }

    fn command(&self, line: &str) {
        self.fx.server.execute(line);
    }

    fn banlist(&self) -> String {
        let captured = Arc::new(Mutex::new(Vec::new()));
        let output = Arc::clone(&captured);
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_writer(move || LogCapture(Arc::clone(&output)))
            .finish();
        tracing::subscriber::with_default(subscriber, || self.command("banlist"));
        let bytes = std::mem::take(&mut *captured.lock().expect("capture lock"));
        String::from_utf8(bytes).expect("UTF-8 log output")
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        self.fx.server.shutdown();
    }
}

struct LogCapture(Arc<Mutex<Vec<u8>>>);

impl Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().expect("capture lock").write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[test]
fn console_ban_kicks_and_rejects_the_verified_identity_after_server_restart() {
    let dir = tempfile::tempdir().expect("moderation test directory");
    let store = dir.path().join("moderation");
    let identity = Identity::Persistent(dir.path().join("identity.bin"));
    let license = {
        let h = Harness::new(&store, false);
        let player = h.admit("Original name", &identity);
        let license = format!("license:{}", player.fingerprint());
        h.command(&format!("ban {} breaking the rules", player.player()));
        h.expect_kick(&player, "breaking the rules");
        h.reject(&identity, "breaking the rules");
        license
    };

    {
        let h = Harness::new(&store, false);
        h.reject(&identity, "breaking the rules");
        let _other = h.admit("Original name", &Identity::Ephemeral);
        let record = h.banlist();
        assert!(
            record.lines().any(|line| line.contains(&license)
                && line.contains("breaking the rules")
                && line.contains("author=console")
                && line.contains("expires=permanent")),
            "expected persisted canonical license, reason, and author in {record}"
        );
        h.command(&format!("unban {}", license.to_uppercase()));
        assert!(!h.banlist().contains(&license));
    }
    let h = Harness::new(&store, false);
    let player = h.admit("Changed name", &identity);
    assert_eq!(format!("license:{}", player.fingerprint()), license);
}

#[test]
fn allowlist_is_opt_in_persists_and_rejects_before_connecting_handlers() {
    let dir = tempfile::tempdir().expect("moderation test directory");
    let store = dir.path().join("moderation");
    let identity = Identity::Persistent(dir.path().join("allowed.bin"));
    let license = {
        let h = Harness::new(&store, false);
        let player = h.admit("Initially unlisted", &identity);
        let license = format!("license:{}", player.fingerprint());
        h.command(&format!("allowlist_add {}", license.to_uppercase()));
        license
    };

    {
        let h = Harness::new(&store, true);
        h.reject(&Identity::Ephemeral, "allowlist");
        let _player = h.admit("On the allowlist", &identity);
        h.command(&format!("allowlist_remove {license}"));
    }
    let h = Harness::new(&store, true);
    h.reject(&identity, "allowlist");
    h.command("set sv_allowlistEnabled false");
    let _player = h.admit("Allowlist disabled", &identity);
}

#[test]
fn damaged_moderation_files_refuse_admission_before_scripts() {
    let directory = tempfile::tempdir().expect("moderation test directory");
    std::fs::write(directory.path().join("moderation-bans.kvp"), b"damaged log")
        .expect("write damaged moderation data");
    let h = Harness::new(directory.path(), false);
    h.reject(&Identity::Ephemeral, "moderation data is unavailable");
}

#[test]
fn timed_ban_stops_blocking_the_same_identity_when_it_expires() {
    let dir = tempfile::tempdir().expect("moderation test directory");
    let h = Harness::new(&dir.path().join("moderation"), false);
    let identity = Identity::Persistent(dir.path().join("identity.bin"));
    let player = h.admit("Before timed ban", &identity);
    let license = format!("license:{}", player.fingerprint());
    player.disconnect();

    h.command(&format!("ban {license} --for 3 short break"));
    h.reject(&identity, "short break");
    let deadline = Instant::now() + TIMEOUT;
    loop {
        assert!(Instant::now() < deadline, "timed ban did not expire");
        match h.connect("After timed ban", &identity) {
            Ok(player) => {
                assert_eq!(format!("license:{}", player.fingerprint()), license);
                break;
            }
            Err(NetError::Rejected(reason)) if reason.contains("short break") => {
                thread::sleep(Duration::from_millis(100));
            }
            Err(other) => panic!("unexpected reconnect error: {other}"),
        }
    }
    assert_eq!(h.call("probe", "attempts", &[]), [Value::Int(2)]);
    assert!(
        !h.banlist().contains(&license),
        "expired ban must not be listed"
    );
}

#[test]
fn lua_and_javascript_temp_bans_require_the_calling_resources_ace() {
    let dir = tempfile::tempdir().expect("moderation test directory");
    let h = Harness::new(&dir.path().join("moderation"), false);
    h.fx.add_resource(
        "mod_lua",
        &manifest(&["mod.lua"], &[], &[]),
        &[(
            "mod.lua",
            r"exports('temp', function(id, reason)
                local ok, err = pcall(TempBanPlayer, id, reason)
                if not ok then assert(tostring(err):find('command.ban', 1, true), tostring(err)) end
                return ok
            end)",
        )],
    );
    h.fx.add_resource(
        "mod_js",
        &manifest(&["mod.js"], &[], &[]),
        &[(
            "mod.js",
            r"exports('temp', (id, reason) => {
                try { TempBanPlayer(id, reason); return true; }
                catch (err) { if (!String(err).includes('command.ban')) throw err; return false; }
            });",
        )],
    );
    h.command("refresh");
    for resource in ["mod_lua", "mod_js"] {
        h.fx.manager()
            .start(resource)
            .expect("start moderator script");
        let identity = Identity::Persistent(dir.path().join(format!("{resource}.bin")));
        let player = h.admit(resource, &identity);
        let reason = format!("{resource} asked for a timeout");
        let args = [
            Value::Int(i64::from(player.player())),
            Value::from(reason.as_str()),
        ];
        assert_eq!(h.call(resource, "temp", &args), [Value::Bool(false)]);
        assert!(!h.banlist().contains(&reason));

        h.command(&format!("add_ace resource.{resource} command.ban allow"));
        assert_eq!(h.call(resource, "temp", &args), [Value::Bool(true)]);
        let record = h.banlist();
        let license = format!("license:{}", player.fingerprint());
        assert!(
            record.lines().any(|line| line.contains(&license)
                && line.contains(&reason)
                && line.contains(&format!("author=resource.{resource}"))
                && line.contains("expires=")
                && !line.contains("expires=permanent")),
            "expected a temporary ban attributed to {resource} in {record}"
        );
        h.expect_kick(&player, &reason);
        h.reject(&identity, &reason);
    }
}

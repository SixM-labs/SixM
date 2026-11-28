//! Console commands: the built-in set, `exec`, the access control commands and
//! dispatch to script commands and convars.
//!
//! A line comes from the console, from a connected player or from a script
//! through `ExecuteCommand`. The console may run everything. A player or a
//! resource may run a built-in command, or a restricted script command, only
//! when its access control entries allow `command.<name>`. A player or a
//! resource never reaches a convar through its bare name.

use std::net::SocketAddr;
use std::path::Path;
use std::time::{Duration, Instant};
use std::{fs, io};

use sixm_core::{
    ClientTarget, ConvarKind, EventSource, Host, ResourceDirectory, ResourceName, ResourceState,
    ScriptError, Value, normalize_resource_path,
};
use tracing::{debug, error, info, warn};

use crate::access::Permission;
use crate::config::tokenize;
use crate::convars::{Convars, ENDPOINT, MAX_BAN_SECONDS, MYSQL_CONNECTION_STRING};
use crate::filters::ChannelAction;
use crate::manager::{ManagerError, ResourceManager};
use crate::moderation::parse_license;
use crate::network::{DROP_SCRIPT, DROP_SERVER, DropOrigin};
use crate::perf::{format_kib, format_millis, per_second};

/// Deepest `exec` nesting. A file that includes itself stops here.
const MAX_EXEC_DEPTH: usize = 16;
/// Maximum commands drained per console line, input, or frame.
const MAX_QUEUED_COMMANDS: usize = 1000;

/// Built-in command names, as listed by `help` and `cmdlist`.
pub(crate) const BUILT_IN: [&str; 45] = [
    "add_ace",
    "add_convar_permission",
    "add_principal",
    "allowlist_add",
    "allowlist_remove",
    "ban",
    "banlist",
    "cancel_restart",
    "clientkick",
    "cmdlist",
    "con_addchannelfilter",
    "con_channelfilters",
    "con_removechannelfilter",
    "endpoint_add_tcp",
    "endpoint_add_udp",
    "ensure",
    "entities",
    "exec",
    "help",
    "list_aces",
    "list_convar_permissions",
    "list_principals",
    "perf",
    "players",
    "profiler",
    "quit",
    "refresh",
    "remove_ace",
    "remove_convar_permission",
    "remove_principal",
    "resmon",
    "restart",
    "restart_status",
    "say",
    "schedule_restart",
    "set",
    "setr",
    "sets",
    "start",
    "state",
    "status",
    "stop",
    "test_ace",
    "unban",
    "watch_resources",
];

/// Who sent a command line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CommandSource {
    /// Standard input, `server.cfg`, `exec` and `+command`.
    Console,
    /// A connected player, by server id.
    Player(u32),
    /// A script of this resource, through `ExecuteCommand`. The line runs with
    /// the rights of the principal `resource.<name>`.
    Resource(ResourceName),
}

/// Where a command line comes from, and how many `exec` files it is nested in.
#[derive(Debug, Clone)]
pub(crate) struct CommandContext {
    pub(crate) source: CommandSource,
    /// The number of `exec` files around the line.
    depth: usize,
}

impl CommandContext {
    /// The context of a line that `source` sent.
    pub(crate) fn new(source: CommandSource) -> Self {
        Self { source, depth: 0 }
    }

    /// The context of a line in a file that `exec` runs from this context.
    fn nested(&self) -> Self {
        Self {
            source: self.source.clone(),
            depth: self.depth + 1,
        }
    }
}

/// Tokenizes `line` and runs it.
pub(crate) fn run_line(manager: &ResourceManager, line: &str, context: &CommandContext) {
    match tokenize(line) {
        Ok(words) => run_words(manager, &words, line.trim(), context),
        Err(err) => match &context.source {
            CommandSource::Console => error!("cannot parse console command: {err}"),
            CommandSource::Player(player) => {
                info!("player {player} sent a line that does not tokenize: {err}");
            }
            CommandSource::Resource(resource) => {
                warn!("resource `{resource}` ran a line that does not tokenize: {err}");
            }
        },
    }
}

/// Runs one command given as words, name first. `raw` is the line as the
/// script command handler should see it.
pub(crate) fn run_words(
    manager: &ResourceManager,
    words: &[String],
    raw: &str,
    context: &CommandContext,
) {
    let Some((name, args)) = words.split_first() else {
        return;
    };
    let lower = name.to_ascii_lowercase();
    if BUILT_IN.contains(&lower.as_str()) && !permitted(manager, &context.source, &lower) {
        return;
    }
    match lower.as_str() {
        "set" => set_convar(manager, "set", args, ConvarKind::Plain, &context.source),
        "sets" => set_convar(
            manager,
            "sets",
            args,
            ConvarKind::ServerInfo,
            &context.source,
        ),
        "setr" => set_convar(
            manager,
            "setr",
            args,
            ConvarKind::Replicated,
            &context.source,
        ),
        "start" => resource_command(args, "start <resource|[category]>", |resource| {
            if is_category_arg(resource) {
                manager.start_category(resource)
            } else {
                manager.start(resource)
            }
        }),
        "stop" => resource_command(args, "stop <resource|[category]>", |resource| {
            if is_category_arg(resource) {
                manager.stop_category(resource)
            } else {
                manager.stop(resource)
            }
        }),
        "restart" => resource_command(args, "restart <resource|[category]>", |resource| {
            if is_category_arg(resource) {
                manager.restart_category(resource)
            } else {
                manager.restart(resource)
            }
        }),
        "ensure" => resource_command(args, "ensure <resource|[category]>", |resource| {
            if is_category_arg(resource) {
                manager.ensure_category(resource)
            } else {
                manager.ensure(resource)
            }
        }),
        "refresh" => manager.refresh(),
        "resmon" => resmon(manager, args),
        "endpoint_add_udp" => endpoint(manager, args, false),
        "endpoint_add_tcp" => endpoint(manager, args, true),
        "perf" => perf(manager, args),
        "profiler" => profiler(manager, args),
        "players" => players(manager),
        "status" => status(manager, args),
        "clientkick" => clientkick(manager, args, &context.source),
        "ban" => report_moderation("ban", ban(manager, args, &context.source)),
        "unban" | "allowlist_add" | "allowlist_remove" => {
            report_moderation(&lower, update_moderation_list(manager, args, &lower));
        }
        "banlist" => report_moderation("banlist", banlist(manager, args)),
        "say" => say(manager, args, &context.source),
        "schedule_restart" => schedule_restart(manager, args),
        "cancel_restart" => cancel_restart(manager, args),
        "restart_status" => restart_status(manager, args),
        "cmdlist" => cmdlist(manager, args),
        "con_addchannelfilter" => con_add_channel_filter(manager, args),
        "con_channelfilters" => con_channel_filters(manager, args),
        "con_removechannelfilter" => con_remove_channel_filter(manager, args),
        "entities" => entities(manager),
        "state" => state(manager, args),
        "quit" => quit(manager, args),
        "exec" => exec(manager, args, context),
        "help" => help(manager),
        "add_ace" => add_ace(manager, args),
        "add_convar_permission" => add_convar_permission(manager, args, &context.source),
        "remove_ace" => remove_ace(manager, args),
        "remove_convar_permission" => remove_convar_permission(manager, args, &context.source),
        "add_principal" => add_principal(manager, args),
        "remove_principal" => remove_principal(manager, args),
        "list_aces" => list_aces(manager, args),
        "list_convar_permissions" => list_convar_permissions(manager, args, &context.source),
        "list_principals" => list_principals(manager, args),
        "test_ace" => test_ace(manager, args),
        "watch_resources" => watch_resources(manager, args, &context.source),
        _ => run_script_or_convar(manager, name, &lower, args, raw, &context.source),
    }
}

/// Whether `source` may run `command`, a built-in or restricted command in
/// lower case. The console may run everything. A player is checked as
/// `player.<id>` and a resource as `resource.<name>`, both against
/// `command.<name>`. A refusal is logged with the sender and the name.
fn permitted(manager: &ResourceManager, source: &CommandSource, command: &str) -> bool {
    match source {
        CommandSource::Console => true,
        CommandSource::Player(player) => {
            let allowed = manager.player_may(*player, &format!("command.{command}"));
            if !allowed {
                info!("player {player} may not run `{command}`");
            }
            allowed
        }
        CommandSource::Resource(resource) => {
            let allowed = manager.resource_may(resource, &format!("command.{command}"));
            if !allowed {
                warn!("resource `{resource}` may not run `{command}`");
            }
            allowed
        }
    }
}

/// The first argument of a script command: the player's id, or `0` for the
/// console and for a resource's line.
fn caller_id(source: &CommandSource) -> Value {
    Value::Int(match source {
        CommandSource::Console | CommandSource::Resource(_) => 0,
        CommandSource::Player(player) => i64::from(*player),
    })
}

/// Runs a script command, or prints or sets an existing convar, or reports an
/// unknown name. `lower` is `name` in lower case. A restricted script command
/// is checked for a player or a resource. A player or a resource may not read
/// or set a convar by its name.
fn run_script_or_convar(
    manager: &ResourceManager,
    name: &str,
    lower: &str,
    args: &[String],
    raw: &str,
    source: &CommandSource,
) {
    if lower == MYSQL_CONNECTION_STRING {
        warn!("use set for mysql_connection_string");
        return;
    }
    if let Some(command) = manager.script_command(lower) {
        if command.restricted && !permitted(manager, source, lower) {
            return;
        }
        let call_args = [
            caller_id(source),
            Value::Array(args.iter().map(|arg| Value::from(arg.as_str())).collect()),
            Value::from(raw),
        ];
        if let Err(err) = manager.call_ref(&command.handler, &call_args) {
            error!("command `{name}` failed: {err}");
        }
        return;
    }
    if let Some(value) = manager.convar(name) {
        match source {
            CommandSource::Player(player) => {
                info!("player {player} may not read or set the convar `{name}`");
            }
            CommandSource::Resource(resource) => {
                warn!("resource `{resource}` may not read or set the convar `{name}`");
            }
            CommandSource::Console if args.is_empty() => {
                match manager.convar_kind(name).unwrap_or(ConvarKind::Plain) {
                    ConvarKind::Plain => info!("{name} = \"{value}\""),
                    kind => info!("{name} = \"{value}\" ({})", kind.as_str()),
                }
            }
            CommandSource::Console => {
                store_convar(manager, name, &args.join(" "), ConvarKind::Plain);
            }
        }
        return;
    }
    match source {
        CommandSource::Console => warn!("No such command {name}."),
        CommandSource::Player(player) => debug!("player {player} sent an unknown command `{name}`"),
        CommandSource::Resource(resource) => {
            warn!("resource `{resource}` ran an unknown command `{name}`");
        }
    }
}

/// `set`, `sets` and `setr`: store a convar with `kind`. The value is the rest
/// of the line, joined by single spaces. `command` names the command in the
/// usage line.
fn set_convar(
    manager: &ResourceManager,
    command: &str,
    args: &[String],
    kind: ConvarKind,
    source: &CommandSource,
) {
    let Some((name, value)) = args.split_first() else {
        warn!("usage: {command} <name> <value>");
        return;
    };
    if Convars::is_console_only(name) && !matches!(source, CommandSource::Console) {
        warn!("{} is console-only", name.to_ascii_lowercase());
        return;
    }
    let key = name.to_ascii_lowercase();
    match source {
        CommandSource::Player(player) if manager.convars.borrow().is_restricted(&key) => {
            warn!("player {player} cannot modify restricted convar `{name}`");
            return;
        }
        CommandSource::Resource(resource) if !manager.convars.borrow().can_read(&key, resource) => {
            warn!("resource `{resource}` cannot modify restricted convar `{name}`");
            return;
        }
        CommandSource::Console | CommandSource::Player(_) | CommandSource::Resource(_) => {}
    }
    store_convar(manager, name, &value.join(" "), kind);
}

/// Stores a convar. A refused store is logged, and the convar keeps its value.
fn store_convar(manager: &ResourceManager, name: &str, value: &str, kind: ConvarKind) {
    if let Err(err) = manager.set_convar(name, value, kind) {
        error!("cannot set `{name}`: {err}");
    }
}

fn add_convar_permission(manager: &ResourceManager, args: &[String], source: &CommandSource) {
    if !matches!(source, CommandSource::Console) {
        warn!("add_convar_permission is console-only");
        return;
    }
    let Some([resource, operation, name]) =
        names(args, "add_convar_permission <resource> read <convar>")
    else {
        return;
    };
    if !operation.eq_ignore_ascii_case("read") {
        warn!("usage: add_convar_permission <resource> read <convar>");
        return;
    }
    if let Err(error) = manager.convars.borrow_mut().add_reader(name, resource) {
        error!("cannot add a reader for `{name}`: {error}");
    }
}

fn remove_convar_permission(manager: &ResourceManager, args: &[String], source: &CommandSource) {
    if !matches!(source, CommandSource::Console) {
        warn!("remove_convar_permission is console-only");
        return;
    }
    let Some([resource, operation, name]) =
        names(args, "remove_convar_permission <resource> read <convar>")
    else {
        return;
    };
    if !operation.eq_ignore_ascii_case("read") {
        warn!("usage: remove_convar_permission <resource> read <convar>");
        return;
    }
    let (removed, still_restricted) = manager.convars.borrow_mut().remove_reader(name, resource);
    match (removed, still_restricted) {
        (true, true) => info!("removed convar permission {resource} read {name}"),
        (true, false) => {
            info!("removed convar permission {resource} read {name}; `{name}` is now unrestricted");
        }
        (false, _) => warn!("no convar permission {resource} read {name}"),
    }
}

fn list_convar_permissions(manager: &ResourceManager, args: &[String], source: &CommandSource) {
    if !matches!(source, CommandSource::Console) {
        warn!("list_convar_permissions is console-only");
        return;
    }
    if !args.is_empty() {
        warn!("usage: list_convar_permissions");
        return;
    }
    let readers = manager.convars.borrow().readers();
    if readers.is_empty() {
        info!("No convar permissions");
        return;
    }
    for (convar, resource) in readers {
        info!("convar_permission {resource} read {convar}");
    }
}

/// Whether `arg` names a resource category, such as `[core]`. The bracketed
/// form always means a category.
fn is_category_arg(arg: &str) -> bool {
    arg.len() > 2 && arg.starts_with('[') && arg.ends_with(']')
}

/// Runs a resource command with the resource name as its only argument.
fn resource_command(
    args: &[String],
    usage: &str,
    action: impl FnOnce(&str) -> Result<(), ManagerError>,
) {
    if let Some(resource) = args.first() {
        report(action(resource));
    } else {
        warn!("usage: {usage}");
    }
}

/// Logs a failed resource operation. Refusals that are expected, such as
/// stopping a resource that is not running, are warnings.
fn report(result: Result<(), ManagerError>) {
    if let Err(err) = result {
        match &err {
            ManagerError::Canceled(_)
            | ManagerError::NotRunning(_)
            | ManagerError::UnknownCategory(_) => warn!("{err}"),
            _ => error!("{err}"),
        }
    }
}

/// `endpoint_add_udp <ip:port>`: sets the address the server listens on. It
/// applies at the next start. `endpoint_add_tcp` is an alias: TCP (HTTP) and
/// UDP (the game) share this address.
fn endpoint(manager: &ResourceManager, args: &[String], alias: bool) {
    if alias {
        info!("endpoint_add_tcp sets the address for both TCP (HTTP) and UDP (game)");
    }
    let Some(address) = args.first() else {
        warn!("usage: endpoint_add_udp <ip:port>");
        return;
    };
    match address.parse::<SocketAddr>() {
        Ok(_) => {
            store_convar(manager, ENDPOINT, address, ConvarKind::Plain);
            info!("Listening address set to {address}; it applies at the next start");
        }
        Err(err) => error!("endpoint_add_udp: `{address}` is not an ip:port address: {err}"),
    }
}

/// `players`: lists the connected players with their server id, name, license and endpoint.
fn players(manager: &ResourceManager) {
    let players = manager.player_list();
    if players.is_empty() {
        info!("No players are connected");
        return;
    }
    info!("{} player(s) connected", players.len());
    for (id, player) in players {
        let license = manager
            .identifiers_of(id)
            .into_iter()
            .find(|identifier| identifier.starts_with("license:"))
            .unwrap_or_default();
        info!("{id:>5}  {}  {license}  {}", player.name, player.endpoint);
    }
}

/// `status`: prints the server summary and each connected player with id, name,
/// round-trip ping, identifiers, and endpoint.
fn status(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: status");
        return;
    }
    let (server_name, max_clients) = {
        let convars = manager.convars.borrow();
        (convars.server_name().to_owned(), convars.max_clients())
    };
    let running = manager.running_resources().len();
    let total = manager.resource_names().len();
    let players = manager.player_list();
    info!(
        "server: {server_name}, resources: {running}/{total}, players: {}/{max_clients}",
        players.len()
    );
    for (id, player) in players {
        let ping = manager
            .player_round_trip(id)
            .map_or_else(|| "-".to_owned(), |rtt| format!("{} ms", rtt.as_millis()));
        let identifiers = manager.identifiers_of(id).join(", ");
        info!(
            "{id:>5}  {}  ping {ping}  {identifiers}  {}",
            player.name, player.endpoint
        );
    }
}

/// `clientkick <id> [reason]`: kicks a connected player with an optional reason.
fn clientkick(manager: &ResourceManager, args: &[String], source: &CommandSource) {
    let Some((id_arg, rest)) = args.split_first() else {
        warn!("usage: clientkick <id> [reason]");
        return;
    };
    let Ok(id) = id_arg.parse::<u32>() else {
        warn!("usage: clientkick <id> [reason]");
        return;
    };
    if id == 0 {
        warn!("usage: clientkick <id> [reason]");
        return;
    }
    if !manager.player_ids().contains(&id) || manager.player_details(id).is_none() {
        warn!("clientkick: unknown player {id}");
        return;
    }
    let reason = if rest.is_empty() {
        "Kicked from server".to_owned()
    } else {
        rest.join(" ")
    };
    let origin = match source {
        CommandSource::Resource(resource) => DropOrigin {
            resource: resource.to_string(),
            code: DROP_SCRIPT,
        },
        CommandSource::Console | CommandSource::Player(_) => DropOrigin {
            resource: String::new(),
            code: DROP_SERVER,
        },
    };
    manager.queue_drop(id, &reason, origin);
    info!("kicking player {id}: {reason}");
}

fn report_moderation(command: &str, result: Result<(), ScriptError>) {
    if let Err(err) = result {
        warn!("{command}: {err}");
    }
}

fn ban(
    manager: &ResourceManager,
    args: &[String],
    source: &CommandSource,
) -> Result<(), ScriptError> {
    let usage =
        || ScriptError::Runtime("usage: ban <id|license> [--for <seconds>] [reason]".to_owned());
    let (target, rest) = args.split_first().ok_or_else(usage)?;
    let fingerprint = if let Ok(id) = target.parse::<u32>() {
        manager
            .player_fingerprint(id)
            .ok_or_else(|| ScriptError::Runtime(format!("unknown player {id}")))?
    } else {
        parse_license(target)?
    };
    let (duration, reason) = if let [flag, rest @ ..] = rest
        && flag == "--for"
    {
        let (seconds, reason) = rest.split_first().ok_or_else(usage)?;
        let seconds = seconds
            .parse::<u64>()
            .ok()
            .filter(|seconds| (1..=MAX_BAN_SECONDS).contains(seconds))
            .ok_or_else(|| {
                ScriptError::Runtime(format!(
                    "ban duration must be 1 to {MAX_BAN_SECONDS} seconds"
                ))
            })?;
        (Some(Duration::from_secs(seconds)), reason)
    } else {
        (None, rest)
    };
    let (author, origin) = match source {
        CommandSource::Console => (
            "console".to_owned(),
            DropOrigin {
                resource: String::new(),
                code: DROP_SERVER,
            },
        ),
        CommandSource::Player(id) => {
            let author = manager.player_fingerprint(*id).map_or_else(
                || format!("player.{id}"),
                |fingerprint| format!("identifier.license:{fingerprint}"),
            );
            (
                author,
                DropOrigin {
                    resource: String::new(),
                    code: DROP_SERVER,
                },
            )
        }
        CommandSource::Resource(name) => (
            format!("resource.{name}"),
            DropOrigin {
                resource: name.to_string(),
                code: DROP_SCRIPT,
            },
        ),
    };
    manager.ban_license(fingerprint, &reason.join(" "), &author, duration, &origin)?;
    info!("banned license:{fingerprint} (author={author})");
    Ok(())
}

fn update_moderation_list(
    manager: &ResourceManager,
    args: &[String],
    command: &str,
) -> Result<(), ScriptError> {
    let [license] = args else {
        return Err(ScriptError::Runtime(format!("usage: {command} <license>")));
    };
    let fingerprint = parse_license(license)?;
    let changed = manager.with_moderation(|store| match command {
        "unban" => Ok(store.unban(fingerprint)),
        "allowlist_add" => store.allowlist_add(fingerprint),
        "allowlist_remove" => Ok(store.allowlist_remove(fingerprint)),
        _ => unreachable!("known moderation list command"),
    })?;
    if changed {
        info!("{command}: updated license:{fingerprint}");
    } else {
        info!("{command}: no change for license:{fingerprint}");
    }
    Ok(())
}

fn banlist(manager: &ResourceManager, args: &[String]) -> Result<(), ScriptError> {
    if !args.is_empty() {
        return Err(ScriptError::Runtime("usage: banlist".to_owned()));
    }
    manager.with_moderation(|store| {
        let bans = store.active_bans();
        if bans.is_empty() {
            info!("no active bans");
        }
        for (fingerprint, ban) in bans {
            let expiry = ban
                .expires_at_ms
                .map_or_else(|| "permanent".to_owned(), |epoch| epoch.to_string());
            info!(
                "license:{fingerprint} author={} expires={expiry} reason={}",
                ban.author, ban.reason
            );
        }
        Ok(())
    })
}

/// `say <text>`: sends a chat message as `Console` or the calling player.
fn say(manager: &ResourceManager, args: &[String], source: &CommandSource) {
    let joined = args.join(" ");
    let cleaned = clean_control_chars(&joined);
    let message = cleaned.trim();
    if message.is_empty() {
        warn!("usage: say <text>");
        return;
    }
    if message.len() > 256 {
        warn!("say: message exceeds 256 bytes");
        return;
    }
    let (player, author) = match source {
        CommandSource::Console | CommandSource::Resource(_) => (0_i64, "Console".to_owned()),
        CommandSource::Player(id) => {
            let Some(details) = manager.player_details(*id) else {
                return;
            };
            (i64::from(*id), clean_control_chars(&details.name))
        }
    };
    broadcast_chat(manager, player, &author, message, "say");
}

/// Sends a cancelable `chatMessage`, then the stock chat event when chat runs.
/// The log line remains the fallback for servers without the chat resource.
fn broadcast_chat(
    manager: &ResourceManager,
    player: i64,
    author: &str,
    message: &str,
    label: &str,
) {
    if manager.resource_state("chat") == ResourceState::Started {
        let canceled = manager.dispatch(
            "chatMessage",
            EventSource::Local,
            &[
                Value::Int(player),
                Value::from(author),
                Value::from(message),
            ],
        );
        if canceled {
            return;
        }
        info!("{author}: {message}");
        let payload = Value::Map(vec![(
            Value::from("args"),
            Value::Array(vec![Value::from(author), Value::from(message)]),
        )]);
        if let Err(err) =
            manager.send_client_event("chat:addMessage", ClientTarget::All, &[payload])
        {
            warn!("{label}: failed to broadcast chat:addMessage: {err}");
        }
    } else {
        info!("{author}: {message}");
    }
}

pub(crate) fn announce_restart(manager: &ResourceManager, remaining: Option<u64>) {
    if let Some(seconds) = remaining {
        let text = if seconds == 1 {
            "Server restarting in 1 second".to_owned()
        } else {
            format!("Server restarting in {seconds} seconds")
        };
        broadcast_chat(manager, 0, "Server", &text, "restart");
    } else {
        broadcast_chat(manager, 0, "Server", "Server restarting now", "restart");
    }
}

fn schedule_restart(manager: &ResourceManager, args: &[String]) {
    let [seconds] = args else {
        warn!("usage: schedule_restart <seconds> (1..=604800)");
        return;
    };
    let Ok(seconds) = seconds.parse::<u64>() else {
        warn!("schedule_restart: seconds must be in 1..=604800");
        return;
    };
    if !(1..=604_800).contains(&seconds) {
        warn!("schedule_restart: seconds must be in 1..=604800");
        return;
    }
    manager
        .restart_scheduler
        .borrow_mut()
        .schedule_override(seconds, Instant::now());
    info!("Restart scheduled in {seconds} seconds");
}

fn cancel_restart(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: cancel_restart");
        return;
    }
    manager.restart_scheduler.borrow_mut().cancel();
    info!("Scheduled restart canceled");
}

fn restart_status(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: restart_status");
        return;
    }
    let scheduler = manager.restart_scheduler.borrow();
    if let Some(deadline) = scheduler.deadline() {
        let remaining = deadline.saturating_duration_since(Instant::now()).as_secs();
        let kind = if scheduler.is_override() {
            "override"
        } else {
            "configured"
        };
        info!("Restart scheduled in {remaining} seconds ({kind})");
    } else {
        info!("No restart is scheduled");
    }
}

fn clean_control_chars(text: &str) -> String {
    text.chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect()
}

/// `cmdlist`: lists all built-in and registered script commands in sorted order.
fn cmdlist(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: cmdlist");
        return;
    }
    for name in BUILT_IN {
        info!("{name}");
    }
    for (name, restricted) in manager.script_commands() {
        if restricted {
            info!("{name} (restricted)");
        } else {
            info!("{name}");
        }
    }
}

/// `resmon`: prints live per-resource tick CPU (avg/max), heap size, and event counts.
fn resmon(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: resmon");
        return;
    }
    let snapshot = manager.resmon_snapshot();
    if snapshot.is_empty() {
        info!("No resources are running");
        return;
    }
    for (name, stats) in snapshot {
        info!(
            "{name}  avg {} ms  max {} ms  heap {} KiB  events {}/{} ({}f)",
            format_millis(stats.avg_tick_micros),
            format_millis(u64::from(stats.max_tick_micros)),
            format_kib(stats.heap_bytes),
            stats.window_events,
            stats.total_events,
            stats.samples,
        );
    }
}

/// `perf`: prints the frame times of the recent frames against the tick budget,
/// the load, and the network rates since the previous `perf` call, or since the
/// server started.
fn perf(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: perf");
        return;
    }
    let tick_rate = manager.tick_rate();
    let budget = 1_000_000 / tick_rate;
    let summary = manager.frames.borrow().summary();
    if let Some(frames) = summary {
        info!(
            "frames: {} recorded, average {} ms, p50 {} ms, p99 {} ms, max {} ms",
            frames.count,
            format_millis(frames.average),
            format_millis(frames.p50),
            format_millis(frames.p99),
            format_millis(frames.max),
        );
    } else {
        info!("frames: none recorded yet");
    }
    info!(
        "tick rate {tick_rate} per second, budget {} ms per frame",
        format_millis(budget)
    );
    info!(
        "{} players, {} entities, {} running resources",
        manager.player_ids().len(),
        manager.entity_list().len(),
        manager.running_resources().len()
    );
    let now = Instant::now();
    let traffic = manager.network_traffic();
    let (since, previous) = manager.perf_mark.replace((now, traffic));
    let millis = now.saturating_duration_since(since).as_millis();
    info!(
        "network over {:.1} s: sent {} KiB/s ({} frames/s), received {} KiB/s ({} frames/s)",
        now.saturating_duration_since(since).as_secs_f64(),
        per_second(
            traffic.bytes_sent.saturating_sub(previous.bytes_sent),
            1024,
            millis
        ),
        per_second(
            traffic.frames_sent.saturating_sub(previous.frames_sent),
            1,
            millis
        ),
        per_second(
            traffic
                .bytes_received
                .saturating_sub(previous.bytes_received),
            1024,
            millis
        ),
        per_second(
            traffic
                .frames_received
                .saturating_sub(previous.frames_received),
            1,
            millis
        ),
    );
}

/// Drains queued script commands, applying deferrals and drops.
pub(crate) fn drain_queued(manager: &ResourceManager) {
    let mut ran = 0;
    loop {
        manager.apply_deferral_calls();
        manager.apply_drops();
        let Some((line, source)) = manager.pop_command() else {
            return;
        };
        if ran == MAX_QUEUED_COMMANDS {
            let dropped = manager.discard_commands() + 1;
            warn!("more than {MAX_QUEUED_COMMANDS} commands queued at once; dropped {dropped}");
            return;
        }
        ran += 1;
        run_line(manager, &line, &CommandContext::new(source));
    }
}

/// `profiler <record [frames] | stop | status | saveJSON <path>>`
fn profiler(manager: &ResourceManager, args: &[String]) {
    let Some((sub, rest)) = args.split_first() else {
        warn!("usage: profiler <record [frames] | stop | status | saveJSON <path>>");
        return;
    };
    match sub.to_ascii_lowercase().as_str() {
        "record" => {
            let max_frames = match rest {
                [] => None,
                [count] => match count.parse::<u32>() {
                    Ok(n) if n > 0 => Some(n),
                    _ => {
                        warn!("usage: profiler record [positive-frame-count]");
                        return;
                    }
                },
                _ => {
                    warn!("usage: profiler record [frames]");
                    return;
                }
            };
            manager.profiler.borrow_mut().start(max_frames);
            manager.profiler_active.set(true);
            if let Some(n) = max_frames {
                info!("profiler recording next {n} frames");
            } else {
                info!("profiler recording until stopped");
            }
        }
        "stop" => {
            if !rest.is_empty() {
                warn!("usage: profiler stop");
                return;
            }
            let frames = manager.profiler.borrow_mut().stop();
            manager.profiler_active.set(false);
            info!("profiler stopped ({frames} frames recorded)");
        }
        "status" => {
            if !rest.is_empty() {
                warn!("usage: profiler status");
                return;
            }
            let status = manager.profiler.borrow().status();
            let state = if status.recording {
                match status.frames_remaining {
                    Some(left) => format!("recording ({left} frames remaining)"),
                    None => "recording".to_owned(),
                }
            } else {
                "stopped".to_owned()
            };
            info!(
                "profiler: {state}, {} frames, {} events{}",
                status.recorded_frames,
                status.event_count,
                if status.truncated { " (truncated)" } else { "" }
            );
        }
        "savejson" => {
            let [path] = rest else {
                warn!("usage: profiler saveJSON <relative-path>");
                return;
            };
            let Some(rel) = normalize_resource_path(path) else {
                error!("profiler saveJSON: invalid relative path `{path}`");
                return;
            };
            let bytes = manager.profiler.borrow().to_chrome_trace_json();
            if let Err(err) = write_relative_file(Path::new(&rel), &bytes) {
                error!("profiler saveJSON `{rel}` failed: {err}");
                return;
            }
            info!("profiler trace written to {rel} ({} bytes)", bytes.len());
        }
        _ => warn!("usage: profiler <record [frames] | stop | status | saveJSON <path>>"),
    }
}

fn write_relative_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    fs::write(path, bytes)
}

/// `watch_resources [on|off]`: toggles or prints hot-reload watching for running resources.
fn watch_resources(manager: &ResourceManager, args: &[String], source: &CommandSource) {
    if !matches!(source, CommandSource::Console) {
        warn!("watch_resources is console-only");
        return;
    }
    match args {
        [] => {
            let state = if manager.watch_enabled() { "on" } else { "off" };
            info!("watch_resources is {state}");
        }
        [arg] if arg.eq_ignore_ascii_case("on") => {
            manager.set_watch_enabled(true);
            info!("watch_resources enabled");
        }
        [arg] if arg.eq_ignore_ascii_case("off") => {
            manager.set_watch_enabled(false);
            info!("watch_resources disabled");
        }
        _ => warn!("usage: watch_resources [on|off]"),
    }
}

/// `entities`: lists every entity with its id, kind, model in hex, position and
/// heading, in id order.
fn entities(manager: &ResourceManager) {
    let entities = manager.entity_list();
    info!("{} entities", entities.len());
    for (id, entity, _, _) in entities {
        let [x, y, z] = entity.position;
        info!(
            "{id:>6}  {:?}  model 0x{:08x}  position {x:.2} {y:.2} {z:.2}  heading {:.2}",
            entity.kind, entity.model, entity.rotation[2]
        );
    }
}

/// `state [bag]`: lists the state bags, or prints the keys of one bag with
/// their values and whether they are replicated.
fn state(manager: &ResourceManager, args: &[String]) {
    let Some(bag) = args.first() else {
        info!("State bags: {}", manager.state_bag_names().join(", "));
        return;
    };
    match manager.state_bag_entries(bag) {
        Some(entries) if entries.is_empty() => info!("State bag {bag} has no keys"),
        Some(entries) => {
            for (key, value, replicated) in entries {
                let flag = if replicated { " (replicated)" } else { "" };
                info!("{bag}.{key} = {value:?}{flag}");
            }
        }
        None => warn!("No such state bag {bag}."),
    }
}

/// `quit [reason]`: asks the server to stop.
fn quit(manager: &ResourceManager, args: &[String]) {
    let reason = if args.is_empty() {
        "requested from the console".to_owned()
    } else {
        args.join(" ")
    };
    info!("Shutting down: {reason}");
    manager.request_quit();
}

/// `exec <file>`: runs each line of a file, as the source that runs `exec`. The
/// path is relative to the working directory, or `@<resource>/<path>` inside
/// an installed resource directory.
fn exec(manager: &ResourceManager, args: &[String], context: &CommandContext) {
    let Some(file) = args.first() else {
        warn!("usage: exec <file>");
        return;
    };
    if context.depth >= MAX_EXEC_DEPTH {
        error!("exec {file}: files are nested more than {MAX_EXEC_DEPTH} levels deep");
        return;
    }
    let Some(bytes) = read_exec_file(manager, file) else {
        return;
    };
    let text = String::from_utf8_lossy(&bytes);
    for (index, line) in text.lines().enumerate() {
        if manager.quit_requested() {
            break;
        }
        match tokenize(line) {
            Ok(words) => run_words(manager, &words, line.trim(), &context.nested()),
            Err(err) => warn!("{file}:{}: {err}", index + 1),
        }
    }
}

fn read_exec_file(manager: &ResourceManager, file: &str) -> Option<Vec<u8>> {
    if let Some(spec) = file.strip_prefix('@') {
        let Some(sep) = spec.find(['/', '\\']) else {
            error!("exec {file}: expected @<resource>/<path>");
            return None;
        };
        let resource = &spec[..sep];
        let rel_raw = &spec[sep + 1..];
        if resource.is_empty() || rel_raw.is_empty() {
            error!("exec {file}: expected @<resource>/<path>");
            return None;
        }
        let Some(normalized) = normalize_resource_path(rel_raw) else {
            error!("exec {file}: invalid resource path `{rel_raw}`");
            return None;
        };
        manager.ensure_scanned();
        let Some(dir) = manager.resource_path(resource) else {
            error!("exec {file}: unknown resource `{resource}`");
            return None;
        };
        let directory = match ResourceDirectory::open(&dir) {
            Ok(directory) => directory,
            Err(err) => {
                error!("exec {file}: {err}");
                return None;
            }
        };
        return match directory.read(&normalized) {
            Ok(bytes) => Some(bytes),
            Err(err) => {
                error!("exec {file}: {err}");
                None
            }
        };
    }
    match fs::read(file) {
        Ok(bytes) => Some(bytes),
        Err(err) => {
            error!("exec {file}: {err}");
            None
        }
    }
}

/// `help`: lists the built-in and script commands.
fn help(manager: &ResourceManager) {
    info!("Built-in commands: {}", BUILT_IN.join(", "));
    let scripts = manager.script_commands();
    if scripts.is_empty() {
        info!("No script commands are registered");
        return;
    }
    let listing: Vec<String> = scripts
        .into_iter()
        .map(|(name, restricted)| {
            if restricted {
                format!("{name} (restricted)")
            } else {
                name
            }
        })
        .collect();
    info!("Script commands: {}", listing.join(", "));
}

/// The `N` words of `args`, which must all be non-empty. Logs `usage` and
/// returns `None` otherwise.
fn names<'a, const N: usize>(args: &'a [String], usage: &str) -> Option<[&'a str; N]> {
    let words = <[&str; N]>::try_from(args.iter().map(String::as_str).collect::<Vec<_>>()).ok();
    match words {
        Some(words) if words.iter().all(|word| !word.is_empty()) => Some(words),
        _ => {
            warn!("usage: {usage}");
            None
        }
    }
}

/// Reads the `allow` or `deny` word of an access command. Logs `usage` when it is neither.
fn permission_arg(word: &str, usage: &str) -> Option<Permission> {
    let permission = Permission::parse(word);
    if permission.is_none() {
        warn!("usage: {usage}");
    }
    permission
}

/// `add_ace <principal> <object> <allow|deny>`: sets the entry of a principal
/// for an object. An earlier entry for the same pair is replaced.
fn add_ace(manager: &ResourceManager, args: &[String]) {
    const USAGE: &str = "add_ace <principal> <object> <allow|deny>";
    let Some([principal, object, word]) = names::<3>(args, USAGE) else {
        return;
    };
    let Some(permission) = permission_arg(word, USAGE) else {
        return;
    };
    manager
        .access
        .borrow_mut()
        .add_ace(principal, object, permission);
    info!("ace {principal} {object} {}", permission.as_str());
}

/// `remove_ace <principal> <object> <allow|deny>`: removes an entry, when it
/// has that permission.
fn remove_ace(manager: &ResourceManager, args: &[String]) {
    const USAGE: &str = "remove_ace <principal> <object> <allow|deny>";
    let Some([principal, object, word]) = names::<3>(args, USAGE) else {
        return;
    };
    let Some(permission) = permission_arg(word, USAGE) else {
        return;
    };
    let removed = manager
        .access
        .borrow_mut()
        .remove_ace(principal, object, permission);
    if removed {
        info!("removed ace {principal} {object} {}", permission.as_str());
    } else {
        warn!("no ace {principal} {object} {}", permission.as_str());
    }
}

/// `add_principal <child> <parent>`: makes `child` inherit from `parent`.
fn add_principal(manager: &ResourceManager, args: &[String]) {
    let Some([child, parent]) = names::<2>(args, "add_principal <child> <parent>") else {
        return;
    };
    manager.access.borrow_mut().add_principal(child, parent);
    info!("principal {child} inherits from {parent}");
}

/// `remove_principal <child> <parent>`: removes an inheritance link.
fn remove_principal(manager: &ResourceManager, args: &[String]) {
    let Some([child, parent]) = names::<2>(args, "remove_principal <child> <parent>") else {
        return;
    };
    let removed = manager.access.borrow_mut().remove_principal(child, parent);
    if removed {
        info!("principal {child} no longer inherits from {parent}");
    } else {
        warn!("no link from {child} to {parent}");
    }
}

/// `list_aces`: lists every entry as `ace <principal> <object> <allow|deny>`.
fn list_aces(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: list_aces");
        return;
    }
    let access = manager.access.borrow();
    let mut count = 0;
    for (principal, object, permission) in access.aces() {
        info!("ace {principal} {object} {}", permission.as_str());
        count += 1;
    }
    if count == 0 {
        info!("No access entries");
    }
}

/// `list_principals`: lists every inheritance link as `principal <child> <parent>`.
fn list_principals(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: list_principals");
        return;
    }
    let access = manager.access.borrow();
    let mut count = 0;
    for (child, parent) in access.links() {
        info!("principal {child} inherits from {parent}");
        count += 1;
    }
    if count == 0 {
        info!("No principal links");
    }
}

/// `test_ace <principal> <object>`: tells whether the principal may use the
/// object, with the same rules that the server applies to players.
fn test_ace(manager: &ResourceManager, args: &[String]) {
    let Some([principal, object]) = names::<2>(args, "test_ace <principal> <object>") else {
        return;
    };
    let verdict = if manager.ace_allowed(principal, object) {
        "allowed"
    } else {
        "denied"
    };
    info!("{principal} is {verdict} {object}");
}

/// `con_channelFilters`: lists active console channel filters.
fn con_channel_filters(manager: &ResourceManager, args: &[String]) {
    if !args.is_empty() {
        warn!("usage: con_channelFilters");
        return;
    }
    let rules = manager.channel_filters().list();
    if rules.is_empty() {
        info!("No console channel filters active");
        return;
    }
    for (pattern, action) in rules {
        info!("channel filter {pattern} -> {action}");
    }
}

/// `con_addChannelFilter <channel> <print|none>`: adds or updates a console channel filter.
fn con_add_channel_filter(manager: &ResourceManager, args: &[String]) {
    const USAGE: &str = "con_addChannelFilter <channel> <print|none>";
    let Some([channel, action_word]) = names::<2>(args, USAGE) else {
        return;
    };
    let Some(action) = ChannelAction::parse(action_word) else {
        warn!("usage: {USAGE}");
        return;
    };
    manager.channel_filters().set(channel, action);
    info!("channel filter {channel} -> {action}");
}

/// `con_removeChannelFilter <channel>`: removes a console channel filter.
fn con_remove_channel_filter(manager: &ResourceManager, args: &[String]) {
    let Some([channel]) = names::<1>(args, "con_removeChannelFilter <channel>") else {
        return;
    };
    if manager.channel_filters().remove(channel) {
        info!("removed channel filter {channel}");
    } else {
        warn!("no channel filter for {channel}");
    }
}

#[cfg(test)]
mod tests {
    use super::BUILT_IN;

    #[test]
    fn built_in_list_is_sorted_and_unique() {
        assert!(BUILT_IN.windows(2).all(|pair| pair[0] < pair[1]));
    }
}

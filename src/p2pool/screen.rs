//! `pickaxe p2pool`: install, update, roll back and run
//! P2Pool, with a screen of lights as Gupaxx shows its processes: P2Pool
//! green when it runs and miners can connect, the BCH node green when it
//! answers on its chain and is synced.
use super::feed::{Feed, GitHub};
use super::launch::{self, Light, State};
use super::release::{self, Check, Installed, Release};
use super::slot::Target;
use super::worker::{self, Live};
use super::{home, peers, Settings, ShareChain};
use crate::cli::P2poolCommand;
use crate::config::{MiningNetwork, RuntimeConfig};
use crate::node::NodeCheck;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Runs one `pickaxe p2pool` command.
pub fn command(
    cfg: &RuntimeConfig,
    command: &P2poolCommand,
    config_path: &Path,
    plain: bool,
) -> Result<(), String> {
    let home = home(config_path);
    match command {
        P2poolCommand::Status => {
            let settings = Settings::load(&home)?;
            match release::installed(&home)? {
                Some(installed) => println!(
                    "installed: {} ({})",
                    installed.label(),
                    installed.binary.display()
                ),
                None => println!("installed: none"),
            }
            match release::check(&home) {
                Ok(Check::UpToDate(tag)) => println!("newest:    {tag} (up to date)"),
                Ok(Check::Available { release, .. }) => println!(
                    "newest:    {}{}, {} (run `pickaxe p2pool update`)",
                    release.label(),
                    if release.prerelease {
                        ", pre-release"
                    } else {
                        ""
                    },
                    release.signature_text()
                ),
                Err(error) => println!("newest:    unknown ({error})"),
            }
            println!(
                "settings:  auto-update {}, {} share chain, {}",
                on_off(settings.auto_update),
                settings.share_chain.as_str(),
                peers_text(&settings)
            );
            println!(
                "peers:     {} (`pickaxe p2pool peers`)",
                peers::summary(cfg.network, &settings.peers, &home)
            );
            println!(
                "releases:  https://github.com/{}/releases",
                release::REPOSITORY
            );
            Ok(())
        }
        P2poolCommand::Update { check } => match release::check(&home)? {
            Check::UpToDate(tag) => {
                println!("P2Pool {tag} is the newest release.");
                Ok(())
            }
            Check::Available { current, release } if *check => {
                println!(
                    "P2Pool {} is available{}; `pickaxe p2pool update` installs it.",
                    release.label(),
                    current.map_or(String::new(), |tag| format!(" (installed: {tag})"))
                );
                Ok(())
            }
            Check::Available { release, .. } => {
                println!("P2Pool {}: {}.", release.tag, release.signature_text());
                let installed = release::install(&home, &release)?;
                println!(
                    "Installed P2Pool {} (SHA-256 {} as published).",
                    installed.tag, installed.sha256
                );
                Ok(())
            }
        },
        P2poolCommand::Rollback => {
            let back = release::rollback(&home)?;
            println!(
                "Back to P2Pool {}; `pickaxe p2pool rollback` again returns to {}.",
                back.tag,
                back.previous
                    .as_ref()
                    .map_or("?", |previous| previous.tag.as_str())
            );
            Ok(())
        }
        P2poolCommand::Set {
            auto_update,
            share_chain,
            peers,
            no_peers,
        } => {
            let mut settings = Settings::load(&home)?;
            if let Some(value) = auto_update {
                settings.auto_update = match value.to_ascii_lowercase().as_str() {
                    "on" => true,
                    "off" => false,
                    _ => return Err(format!("--auto-update {value}: on or off")),
                };
            }
            if let Some(chain) = share_chain {
                settings.share_chain = ShareChain::parse(chain)?;
            }
            if *no_peers {
                settings.peers.clear();
            }
            for peer in peers {
                let peer = peer.trim();
                if !peers::is_dial_address(peer) {
                    return Err(format!(
                        "--peer {peer}: give a P2P address such as /ip4/203.0.113.7/tcp/6884 \
                         or /dns4/pool.example.com/tcp/6884"
                    ));
                }
                if !settings.peers.iter().any(|kept| kept == peer) {
                    settings.peers.push(peer.to_owned());
                }
            }
            settings.save(&home)?;
            println!(
                "P2Pool: auto-update {}, {} share chain, {}.",
                on_off(settings.auto_update),
                settings.share_chain.as_str(),
                peers_text(&settings)
            );
            Ok(())
        }
        P2poolCommand::Peers { check } => {
            let settings = Settings::load(&home)?;
            let dial = check.then(|| peers::dial_list(cfg.network, &settings.peers, false, &home));
            print!(
                "{}",
                peers_report(cfg.network, &settings, &home, dial.as_deref())
            );
            Ok(())
        }
        P2poolCommand::Run {
            no_update,
            standalone,
        } => run(cfg, config_path, plain, *no_update, *standalone),
        // P2Pool's screens: for any node, read from its API.
        P2poolCommand::View { api } => {
            let api = api.clone().unwrap_or_else(super::view::own_api);
            if plain {
                return Err(format!(
                    "P2Pool's screens need a terminal; its web dashboard is at {}/dashboard",
                    super::view::api_base(&api)?
                ));
            }
            let own = crate::config::validate_payout_address(cfg.network, &cfg.payout_address).ok();
            super::view::run(&api, cfg.network, own.as_deref())
        }
    }
}

/// `pickaxe p2pool peers`: the seeds, your peers and the known ones with
/// their last check, and with `--check` what the next start dials.
fn peers_report(
    network: MiningNetwork,
    settings: &Settings,
    home: &Path,
    dial: Option<&[String]>,
) -> String {
    use std::fmt::Write;
    let listing = peers::listing(network, &settings.peers, home);
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut out = String::new();
    let _ = writeln!(out, "P2Pool peers on {}", network.as_str());
    for (title, rows, none) in [
        (
            "Seeds",
            &listing.seeds,
            "none yet (they come with Pickaxe releases)",
        ),
        (
            "Yours",
            &listing.yours,
            "none (`pickaxe p2pool set --peer ADDRESS`)",
        ),
        (
            "Known (P2Pool was connected to them)",
            &listing.known,
            "none yet",
        ),
    ] {
        if rows.is_empty() {
            let _ = writeln!(out, "{title}: {none}");
            continue;
        }
        let _ = writeln!(out, "{title}:");
        for peer in rows {
            let _ = writeln!(out, "  {}  {}", peer.address, peers::describe(peer, now));
        }
    }
    let _ = match dial {
        Some([]) => writeln!(
            out,
            "Next start dials: nobody; P2Pool starts its own share chain and takes \
             peers that dial in."
        ),
        Some(dial) => writeln!(out, "Next start dials:")
            .and_then(|()| dial.iter().try_for_each(|peer| writeln!(out, "  {peer}"))),
        None => writeln!(out, "`pickaxe p2pool peers --check` checks them now."),
    };
    out
}

fn on_off(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

fn peers_text(settings: &Settings) -> String {
    match settings.peers.len() {
        0 => "no peers of your own".into(),
        1 => "1 peer of your own".into(),
        count => format!("{count} peers of your own"),
    }
}

/// Whom this start links with: alone, or how many peers it dials.
fn linked_text(plan: &launch::Plan) -> String {
    if plan.standalone {
        return "alone (standalone)".into();
    }
    let mut text = match plan.dial.get().map_or(0, Vec::len) {
        0 => "linked · no peers to dial yet".to_owned(),
        1 => "linked · dials 1 peer".to_owned(),
        count => format!("linked · dials {count} peers"),
    };
    if peers::seeds(plan.network).is_empty() {
        text.push_str(" · no seeds yet");
    }
    text
}

/// What the update line says.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Update {
    UpToDate,
    Available(Release),
    /// A newer release that is not signed: it never installs by itself,
    /// only when the user asks (`u`, `pickaxe p2pool update`).
    Unsigned(Release),
    /// The release list could not be read.
    Unknown(String),
    Failed(String),
}

impl Update {
    /// The line for a release that waits for the user's say.
    pub(crate) fn unsigned_text(release: &Release) -> String {
        format!(
            "P2Pool {} is unsigned; it installs only when you run `pickaxe p2pool update`",
            release.tag
        )
    }
}

/// Installs `release` by itself, only if it verifies as signed: `None`
/// when it is not (nothing is downloaded then), an error when its
/// signature does not verify or the install fails.
fn install_if_signed(
    home: &Path,
    release: &Release,
    feed: &dyn Feed,
) -> Result<Option<Installed>, String> {
    let verified = release::verify_with(release, feed)?;
    if !verified.trust.is_signed() {
        return Ok(None);
    }
    release::install_verified(home, release, &verified, feed).map(Some)
}

/// The installed P2Pool after applying the update policy at a start: a
/// signed release installs when none is installed. A newer release over an
/// installed one is only offered here: with auto-update on, the update
/// worker installs it once P2Pool serves, with its health check, rollback,
/// store handling and memory of builds that failed, which an install at
/// start would skip.
pub(crate) fn prepare(home: &Path) -> Result<(Installed, Update), String> {
    prepare_with(home, &GitHub)
}

/// `prepare` through `feed`.
pub(crate) fn prepare_with(home: &Path, feed: &dyn Feed) -> Result<(Installed, Update), String> {
    let current = release::installed(home)?.filter(|installed| installed.binary.is_file());
    let checked = release::check_with(home, feed);
    match (current, checked) {
        (None, Ok(Check::Available { release, .. })) => {
            eprintln!(
                "Installing P2Pool {} from {}…",
                release.tag,
                release::REPOSITORY
            );
            match install_if_signed(home, &release, feed)? {
                Some(installed) => Ok((installed, Update::UpToDate)),
                None => Err(format!(
                    "P2Pool {} is unsigned and does not install by itself; \
                     run `pickaxe p2pool update` to install it",
                    release.tag
                )),
            }
        }
        (None, Ok(Check::UpToDate(_))) => {
            Err("P2Pool's binary is missing; run `pickaxe p2pool update`".into())
        }
        (None, Err(error)) => Err(format!(
            "P2Pool is not installed and its releases cannot be read: {}",
            String::from(error)
        )),
        (Some(current), Ok(Check::Available { release, .. })) if release.may_be_signed() => {
            Ok((current, Update::Available(release)))
        }
        (Some(current), Ok(Check::Available { release, .. })) => {
            Ok((current, Update::Unsigned(release)))
        }
        (Some(current), Ok(Check::UpToDate(_))) => Ok((current, Update::UpToDate)),
        (Some(current), Err(error)) => Ok((current, Update::Unknown(String::from(error)))),
    }
}

/// The BCH node as its light shows it, checked every 15 seconds.
pub(crate) struct NodeWatch {
    state: Arc<Mutex<Option<NodeCheck>>>,
    stop: Arc<AtomicBool>,
}

impl NodeWatch {
    pub(crate) fn start(url: String, network: MiningNetwork) -> Self {
        let state = Arc::new(Mutex::new(None));
        let stop = Arc::new(AtomicBool::new(false));
        {
            let (state, stop) = (state.clone(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    let check = crate::node::check_node(&url, network);
                    *state.lock().unwrap_or_else(|e| e.into_inner()) = Some(check);
                    for _ in 0..150 {
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            });
        }
        Self { state, stop }
    }

    pub(crate) fn check(&self) -> Option<NodeCheck> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

impl Drop for NodeWatch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub(crate) fn node_light(check: Option<&NodeCheck>) -> (Light, String) {
    match check {
        None => (Light::Grey, "checking…".into()),
        Some(NodeCheck::Ready { info, .. }) if info.syncing || info.blocks < info.headers => {
            (Light::Yellow, info.summary())
        }
        Some(NodeCheck::Ready { info, .. }) => (Light::Green, info.summary()),
        Some(other) => (Light::Red, other.summary()),
    }
}

/// How a run of the screen ended.
enum Exit {
    Quit,
    /// The user asked for this release: it installs signed or not.
    Update(Release),
}

/// Runs P2Pool until `q` or Ctrl+C, installing an update first as the
/// policy says, and again when `u` asks for one. Unless `no_update`, the
/// update worker runs beside it and, with auto-update on, swaps in a newer
/// signed release while it runs, as `OwnNode` does.
fn run(
    cfg: &RuntimeConfig,
    config_path: &Path,
    plain: bool,
    no_update: bool,
    standalone: bool,
) -> Result<(), String> {
    let home = home(config_path);
    let _owner = super::owner::take(&home, super::owner::OwnerKind::Terminal)
        .map_err(|error| error.message())?;
    let mut settings = Settings::load(&home)?;
    let (mut installed, mut update) = prepare(&home)?;
    let node = cfg
        .custom_node_endpoints()
        .first()
        .map(|node| (*node).to_owned())
        .ok_or("P2Pool needs your BCH node: give --node-rpc http://HOST:PORT")?;
    let stop = Arc::new(AtomicBool::new(false));
    crate::session_control::install_stop(&stop)?;
    let node_watch = NodeWatch::start(node, cfg.network);
    loop {
        let mut plan = launch::plan(cfg, &home, &installed, &settings)?;
        plan.standalone = standalone;
        plan.with_tor_from_env()?;
        let device_url = plan.device_url()?;
        let updates = (!no_update).then(worker::Updates::github);
        let live = worker::start_live(plan, installed, launch::API_PORT, updates)?;
        let plan = live.slot.plan();
        let view = View {
            network: cfg.network,
            plan: &plan,
            device_url,
            started: Instant::now(),
        };
        let exit = if plain {
            report(&stop, &live, &node_watch, &view, &update)
        } else {
            screen(
                &stop,
                &live,
                &node_watch,
                &view,
                &mut update,
                &mut settings,
                &home,
            )
        };
        // The version that runs now, after any update the worker made.
        installed = live.slot.installed();
        // The worker stops first, then P2Pool.
        drop(live);
        match exit? {
            Exit::Quit => return Ok(()),
            Exit::Update(release) => {
                println!("P2Pool {}: {}.", release.tag, release.signature_text());
                match release::install(&home, &release) {
                    Ok(next) => {
                        installed = next;
                        update = Update::UpToDate;
                    }
                    Err(error) => update = Update::Failed(format!("{}: {error}", release.tag)),
                }
            }
        }
    }
}

/// What every frame shows besides the live state.
struct View<'a> {
    network: MiningNetwork,
    plan: &'a launch::Plan,
    device_url: String,
    started: Instant,
}

/// Without a screen: each change of either light as a line, and each new
/// sentence about a live update.
fn report(
    stop: &AtomicBool,
    live: &Live,
    node_watch: &NodeWatch,
    view: &View<'_>,
    update: &Update,
) -> Result<Exit, String> {
    println!(
        "P2Pool {} on {} ({} share chain, {}); devices: {}. Ctrl+C stops.",
        view.plan.tag,
        view.network.as_str(),
        view.plan.settings.share_chain.as_str(),
        linked_text(view.plan),
        view.device_url
    );
    match update {
        Update::Available(release) => println!(
            "P2Pool {} is available: `pickaxe p2pool update`, or auto-update on.",
            release.label()
        ),
        Update::Unsigned(release) => println!("{}", Update::unsigned_text(release)),
        Update::Failed(error) => println!("P2Pool update failed: {error}"),
        Update::Unknown(error) => println!("P2Pool updates unknown: {error}"),
        Update::UpToDate => {}
    }
    let (mut last_p2pool, mut last_node) = (String::new(), String::new());
    let mut last_update = None;
    while !stop.load(Ordering::Relaxed) {
        let p2pool = format!("P2Pool: {}", live.slot.state().headline());
        if p2pool != last_p2pool {
            println!("{p2pool}");
            last_p2pool = p2pool;
        }
        let node = format!("Node: {}", node_light(node_watch.check().as_ref()).1);
        if node != last_node {
            println!("{node}");
            last_node = node;
        }
        let note = live_update(live);
        if note != last_update {
            if let Some(text) = &note {
                println!("Update: {text}");
            }
            last_update = note;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    Ok(Exit::Quit)
}

/// The worker's sentence about the last live update, if it made one.
fn live_update(live: &Live) -> Option<String> {
    live.report
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .last_update
        .clone()
}

#[allow(clippy::too_many_arguments)]
fn screen(
    stop: &AtomicBool,
    live: &Live,
    node_watch: &NodeWatch,
    view: &View<'_>,
    update: &mut Update,
    settings: &mut Settings,
    home: &Path,
) -> Result<Exit, String> {
    use crossterm::{
        event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
        execute,
        terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
    };
    use ratatui::{backend::CrosstermBackend, Terminal};
    enable_raw_mode().map_err(|e| e.to_string())?;
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = disable_raw_mode();
            let _ = execute!(std::io::stdout(), LeaveAlternateScreen);
        }
    }
    let _restore = Restore;
    execute!(std::io::stdout(), EnterAlternateScreen).map_err(|e| e.to_string())?;
    let mut terminal =
        Terminal::new(CrosstermBackend::new(std::io::stdout())).map_err(|e| e.to_string())?;
    let mut status = String::new();
    // P2Pool's screens, which `p` opens over this screen.
    let mut screens: Option<super::view::Screens> = None;
    while !stop.load(Ordering::Relaxed) {
        if let Some(open) = screens.as_ref() {
            terminal
                .draw(|frame| open.draw(frame))
                .map_err(|e| e.to_string())?;
        } else {
            let slot = &live.slot;
            let shown = Shown {
                view,
                tag: slot.installed().tag,
                state: slot.state(),
                running_for: slot.running_for(),
                restarts: slot.restarts(),
                node: node_watch.check(),
                update: &*update,
                auto_update: settings.auto_update,
                last_update: live_update(live),
                log: slot.log(40),
                status: &status,
            };
            terminal
                .draw(|area| draw(area, &shown))
                .map_err(|e| e.to_string())?;
        }
        if !event::poll(Duration::from_millis(250)).map_err(|e| e.to_string())? {
            continue;
        }
        let Event::Key(key) = event::read().map_err(|e| e.to_string())? else {
            continue;
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        if let Some(open) = screens.as_mut() {
            match open.handle_key(key) {
                super::view::Step::Stay => {}
                super::view::Step::Back => screens = None,
                super::view::Step::Quit => return Ok(Exit::Quit),
            }
            continue;
        }
        status.clear();
        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => return Ok(Exit::Quit),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                return Ok(Exit::Quit)
            }
            KeyCode::Char('p') | KeyCode::Char('P') => match super::view::Screens::open(
                &super::view::own_api(),
                view.network,
                Some(&view.plan.bootstrap_address),
                Some("the P2Pool screen"),
            ) {
                Ok(open) => screens = Some(open),
                Err(error) => status = error,
            },
            KeyCode::Char('r') => live.slot.restart(),
            KeyCode::Char('u') => match update {
                Update::Available(release) | Update::Unsigned(release) => {
                    return Ok(Exit::Update(release.clone()))
                }
                _ => status = "No newer P2Pool release to install.".into(),
            },
            // The update worker reads the setting at its next check and
            // installs a signed release waiting then.
            KeyCode::Char('a') => {
                settings.auto_update = !settings.auto_update;
                if let Err(error) = settings.save(home) {
                    status = error;
                }
            }
            _ => {}
        }
    }
    Ok(Exit::Quit)
}

/// One frame's content.
struct Shown<'a> {
    view: &'a View<'a>,
    /// The version that runs now (a live update changes it).
    tag: String,
    state: State,
    running_for: Option<Duration>,
    restarts: u32,
    node: Option<NodeCheck>,
    update: &'a Update,
    auto_update: bool,
    /// The worker's sentence about the last live update.
    last_update: Option<String>,
    log: Vec<String>,
    status: &'a str,
}

pub(crate) fn light_span(light: Light) -> ratatui::text::Span<'static> {
    use ratatui::style::{Color, Style};
    let (mark, color) = match light {
        Light::Green => ("●", Color::Green),
        Light::Yellow => ("●", Color::Yellow),
        Light::Red => ("●", Color::Red),
        Light::Grey => ("○", Color::DarkGray),
    };
    ratatui::text::Span::styled(mark, Style::default().fg(color))
}

fn duration_text(duration: Duration) -> String {
    let seconds = duration.as_secs();
    match seconds {
        0..=59 => format!("{seconds}s"),
        60..=3599 => format!("{}m {:02}s", seconds / 60, seconds % 60),
        _ => format!("{}h {:02}m", seconds / 3600, seconds / 60 % 60),
    }
}

fn draw(frame: &mut ratatui::Frame<'_>, state: &Shown<'_>) {
    use ratatui::{
        layout::{Constraint, Layout},
        style::{Color, Style},
        text::{Line, Span},
        widgets::{Block, Paragraph, Wrap},
    };
    let mut p2pool = state.state.summary();
    if let Some(running) = state.running_for {
        p2pool.push_str(&format!(" · up {}", duration_text(running)));
    }
    let (node_light, node_text) = node_light(state.node.as_ref());
    let update = match state.update {
        Update::UpToDate => "up to date".to_owned(),
        Update::Available(release) => format!(
            "{} is available{}",
            release.label(),
            if state.auto_update {
                " (installs by itself while P2Pool serves)"
            } else {
                " · press u to install"
            }
        ),
        Update::Unsigned(release) => {
            format!("{} is unsigned · press u to install it", release.label())
        }
        Update::Unknown(error) => format!("updates unknown ({error})"),
        Update::Failed(error) => format!("update failed ({error})"),
    };
    let plan = state.view.plan;
    let mut lines = vec![
        Line::from(vec![
            Span::raw("P2Pool   "),
            light_span(state.state.light()),
            Span::raw(format!(" {p2pool}")),
        ]),
        Line::from(vec![
            Span::raw("Node     "),
            light_span(node_light),
            Span::raw(format!(" {node_text}")),
        ]),
        Line::from(format!(
            "Version  {} · auto-update {} · {update}",
            state.tag,
            on_off(state.auto_update)
        )),
        Line::from(format!(
            "Chain    {} share chain · {}",
            plan.settings.share_chain.as_str(),
            linked_text(plan)
        )),
        Line::from(format!("Devices  {}", state.view.device_url)),
        Line::from(format!(
            "Started  {} ago · {} restart{}",
            duration_text(state.view.started.elapsed()),
            state.restarts,
            if state.restarts == 1 { "" } else { "s" }
        )),
    ];
    if let Some(note) = &state.last_update {
        // Under the version line it is about.
        lines.insert(3, Line::from(format!("Update   {note}")));
    }
    if !state.status.is_empty() {
        lines.push(Line::from(Span::styled(
            state.status.to_owned(),
            Style::default().fg(Color::Yellow),
        )));
    }
    let areas = Layout::vertical([
        Constraint::Length(lines.len() as u16 + 2),
        Constraint::Min(4),
        Constraint::Length(1),
    ])
    .split(frame.area());
    frame.render_widget(
        Paragraph::new(lines)
            .wrap(Wrap { trim: false })
            .block(Block::bordered().title(format!(
                " Pickaxe · P2Pool · {} ",
                state.view.network.as_str()
            ))),
        areas[0],
    );
    let shown = state
        .log
        .len()
        .saturating_sub(usize::from(areas[1].height.saturating_sub(2)));
    frame.render_widget(
        Paragraph::new(state.log[shown..].join("\n"))
            .block(Block::bordered().title(" P2Pool's log ")),
        areas[1],
    );
    frame.render_widget(
        Paragraph::new(
            "p P2Pool's screens · u install update · a auto-update on/off · r restart P2Pool · q quit",
        ),
        areas[2],
    );
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::node::NodeInfo;
    use crate::p2pool::feed::tests::FakeFeed;
    use crate::p2pool::release::tests::archive;

    /// A feed whose newest release `tag` has no signature files, and the
    /// archive it serves.
    pub(crate) fn unsigned_feed(tag: &str, archive: &[u8]) -> FakeFeed {
        let name = release::asset_name().unwrap_or("p2poolv2_node.tar.xz");
        let url = |file: &str| format!("https://example.test/{file}");
        let list = serde_json::json!([{
            "tag_name": tag, "published_at": "2026-12-01T00:00:00Z",
            "assets": [
                { "name": name, "browser_download_url": url(name) },
                { "name": format!("{name}.sha256"),
                  "browser_download_url": url(&format!("{name}.sha256")) }
            ]
        }]);
        FakeFeed::new()
            .with(release::RELEASES, list.to_string())
            .with(
                &url(&format!("{name}.sha256")),
                format!("{}  {name}\n", hex::encode(release::sha256(archive))),
            )
            .with(&url(name), archive.to_vec())
    }

    #[test]
    fn prepare_leaves_an_unsigned_newer_release_on_offer_with_auto_update_on() {
        if !crate::p2pool::release::tests::p2pool_ships_here() {
            return;
        }
        let home = crate::p2pool::test_dir("prepare-unsigned");
        let name = release::asset_name().unwrap_or("p2poolv2_node.tar.xz");
        let old = archive(&[(release::BINARY, b"node one")]);
        let current =
            release::install_archive(&home, "v0.0.1", name, &old, release::sha256(&old)).unwrap();
        let new = archive(&[(release::BINARY, b"node two")]);
        let feed = unsigned_feed("v0.0.2", &new);
        let (installed, update) = prepare_with(&home, &feed).unwrap();
        assert_eq!(installed, current);
        match update {
            Update::Unsigned(release) => assert_eq!(release.tag, "v0.0.2"),
            other => panic!("{other:?}"),
        }
        assert_eq!(release::installed(&home).unwrap().unwrap(), current);
        // The archive was never downloaded.
        assert!(!feed
            .requests()
            .iter()
            .any(|url| url == &format!("https://example.test/{name}")));
        std::fs::remove_dir_all(home).unwrap();
    }

    /// A feed whose newest release is the real signed v0.0.1-alpha for
    /// this platform's archive `name`, serving `archive` as its download.
    fn real_signed_feed(name: &str, archive: Vec<u8>) -> FakeFeed {
        use crate::p2pool::release::tests::{REAL_BUNDLE, REAL_RELEASE_JSON, REAL_SUMS, REAL_TAG};
        let sums = std::str::from_utf8(REAL_SUMS).unwrap();
        let url = |file: &str| format!("https://example.test/{file}");
        let asset =
            |file: &str| serde_json::json!({ "name": file, "browser_download_url": url(file) });
        let list = serde_json::json!([{
            "tag_name": REAL_TAG, "published_at": "2026-12-11T13:37:47Z", "prerelease": true,
            "assets": [asset(name), asset(&format!("{name}.sha256")),
                       asset("SHA256SUMS.txt"), asset("SHA256SUMS.txt.sigstore.json"),
                       asset("release.json")]
        }]);
        let entry = crate::update::trust::sums_entry(sums, name).unwrap();
        FakeFeed::new()
            .with(release::RELEASES, list.to_string())
            .with(
                &url(&format!("{name}.sha256")),
                format!("{}  {name}\n", hex::encode(entry)),
            )
            .with(&url("SHA256SUMS.txt"), REAL_SUMS)
            .with(&url("SHA256SUMS.txt.sigstore.json"), REAL_BUNDLE)
            .with(&url("release.json"), REAL_RELEASE_JSON)
            .with(&url(name), archive)
    }

    /// This platform's archive name, when the real release has one.
    fn real_asset() -> Option<&'static str> {
        let sums = std::str::from_utf8(crate::p2pool::release::tests::REAL_SUMS).unwrap();
        release::asset_name().filter(|name| crate::update::trust::sums_entry(sums, name).is_ok())
    }

    // What: with nothing installed, the real signed release (v0.0.1-alpha)
    // installs by itself: verified, then downloaded. The archive here is
    // not the one the signed sums name, so the download's SHA-256 check
    // stops it and nothing is installed.
    // Why: shows the signed path tries to install without being asked,
    // and that a wrong download installs nothing.
    // Look here if: a first P2Pool no longer installs by itself.
    #[test]
    fn prepare_tries_a_signed_release_by_itself() {
        // Only where P2Pool publishes this platform's archive.
        let Some(name) = real_asset() else {
            return;
        };
        let home = crate::p2pool::test_dir("prepare-signed");
        let feed = real_signed_feed(name, archive(&[(release::BINARY, b"not the signed build")]));
        let error = prepare_with(&home, &feed).unwrap_err();
        assert!(error.contains("SHA-256"), "{error}");
        assert!(error.contains("nothing was installed"), "{error}");
        // Verified first, then downloaded.
        let requests = feed.requests();
        let at = |file: &str| {
            requests
                .iter()
                .position(|request| *request == format!("https://example.test/{file}"))
        };
        let bundle = at("SHA256SUMS.txt.sigstore.json").expect("the bundle was read");
        let download = at(name).expect("the archive was downloaded");
        assert!(bundle < download, "{requests:?}");
        assert_eq!(release::installed(&home).unwrap(), None);
        std::fs::remove_dir_all(home).unwrap();
    }

    // What: with a P2Pool installed, a newer signed release is only offered
    // at the start; nothing is verified or downloaded there.
    // Why: the update worker installs it once P2Pool serves, with its
    // health check, rollback, store handling and the builds that failed; an
    // install at start skipped all of them and put a failed build back at
    // every restart.
    // Look here if: a build that was rolled back returns after a restart.
    #[test]
    fn prepare_leaves_a_newer_signed_release_to_the_update_worker() {
        let Some(name) = real_asset() else {
            return;
        };
        let home = crate::p2pool::test_dir("prepare-installed");
        let old = archive(&[(release::BINARY, b"node one")]);
        let current =
            release::install_archive(&home, "v0.0.0", name, &old, release::sha256(&old)).unwrap();
        let before = std::fs::read(home.join("installed.json")).unwrap();
        let feed = real_signed_feed(name, archive(&[(release::BINARY, b"node two")]));
        let (installed, update) = prepare_with(&home, &feed).unwrap();
        assert_eq!(installed, current);
        match update {
            Update::Available(release) => {
                assert_eq!(release.tag, crate::p2pool::release::tests::REAL_TAG)
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(feed.requests(), vec![release::RELEASES.to_owned()]);
        assert_eq!(std::fs::read(home.join("installed.json")).unwrap(), before);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn prepare_refuses_to_install_an_unsigned_first_p2pool_by_itself() {
        if !crate::p2pool::release::tests::p2pool_ships_here() {
            return;
        }
        let home = crate::p2pool::test_dir("prepare-first");
        let new = archive(&[(release::BINARY, b"node two")]);
        let feed = unsigned_feed("v0.0.2", &new);
        let error = prepare_with(&home, &feed).unwrap_err();
        assert!(error.contains("unsigned"), "{error}");
        assert!(error.contains("`pickaxe p2pool update`"), "{error}");
        assert_eq!(release::installed(&home).unwrap(), None);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_screen_shows_both_lights_the_version_and_where_devices_connect() {
        let plan = launch::Plan {
            binary: "p2poolv2.exe".into(),
            tag: "v0.0.1-alpha".into(),
            home: "p2pool".into(),
            network: MiningNetwork::Chipnet,
            settings: Settings::default(),
            node_url: "https://node.example:48332".into(),
            login: None,
            zmq: "tcp://node.example:28332".into(),
            bootstrap_address: String::new(),
            authority_secret: [7; 32],
            node_p2p: None,
            operator: None,
            standalone: false,
            tor: None,
            dial: std::sync::OnceLock::new(),
        };
        let view = View {
            network: MiningNetwork::Chipnet,
            plan: &plan,
            device_url: plan.device_url().unwrap(),
            started: Instant::now(),
        };
        let release = Release {
            tag: "v0.0.2".into(),
            published_at: String::new(),
            prerelease: true,
            asset: String::new(),
            asset_url: String::new(),
            sha256_url: String::new(),
            digest: None,
            signed_sums: None,
        };
        let update = Update::Available(release);
        let node = NodeCheck::Ready {
            info: NodeInfo {
                client: "Bitcoin Cash Node 29.2.0".into(),
                chain: "chip".into(),
                blocks: 328_500,
                headers: 328_500,
                syncing: false,
                progress: 1.0,
            },
            follows_photon: true,
        };
        let text = |shown: &Shown<'_>| {
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(140, 30)).unwrap();
            terminal.draw(|area| draw(area, shown)).unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        let running = text(&Shown {
            view: &view,
            tag: plan.tag.clone(),
            state: State::Running {
                tip: Some(1234),
                peers: Some(0),
            },
            running_for: Some(Duration::from_secs(75)),
            restarts: 1,
            node: Some(node),
            update: &update,
            auto_update: false,
            last_update: None,
            log: vec!["INFO Stratum V2 listening on 127.0.0.1:3361".into()],
            status: "",
        });
        for expected in [
            " Pickaxe · P2Pool · chipnet ",
            "P2Pool   ● running · share chain tip 1234 · 0 peers · up 1m 15s",
            "Node     ● Bitcoin Cash Node 29.2.0 · synced at height 328500",
            "Version  v0.0.1-alpha · auto-update off · v0.0.2 is available · press u to install",
            "Chain    mini share chain · linked · no peers to dial yet",
            &format!("Devices  {}", view.device_url),
            "1 restart",
            "Stratum V2 listening on",
            "u install update",
        ] {
            assert!(running.contains(expected), "{expected}: {running}");
        }
        let down = text(&Shown {
            view: &view,
            tag: "v0.0.2".into(),
            state: State::Restarting {
                reason: "the BCH node is not ready: no answer".into(),
                in_secs: 9,
            },
            running_for: None,
            restarts: 2,
            node: Some(NodeCheck::NoAnswer("connection refused".into())),
            update: &Update::UpToDate,
            auto_update: true,
            last_update: Some("v0.0.2 did not start; back on v0.0.1".into()),
            log: vec![],
            status: "",
        });
        assert!(down.contains(
            "P2Pool   ● stopped (the BCH node is not ready: no answer); starting again in 9s"
        ));
        assert!(down.contains("Node     ● no answer (connection refused)"));
        assert!(down.contains("Version  v0.0.2 · auto-update on · up to date"));
        assert!(down.contains("Update   v0.0.2 did not start; back on v0.0.1"));
        assert!(!running.contains("Update   "));
        assert_eq!(node_light(None).0, Light::Grey);
        assert_eq!(duration_text(Duration::from_secs(3_725)), "1h 02m");
        // Linked with peers to dial, and alone.
        let mut linked = plan.clone();
        linked.dial = vec!["/ip4/203.0.113.7/tcp/6884".to_owned(); 2].into();
        assert_eq!(linked_text(&linked), "linked · dials 2 peers");
        let mut mainnet_linked = linked.clone();
        mainnet_linked.network = MiningNetwork::Mainnet;
        assert_eq!(
            linked_text(&mainnet_linked),
            "linked · dials 2 peers · no seeds yet"
        );
        let mut alone = linked;
        alone.standalone = true;
        assert_eq!(linked_text(&alone), "alone (standalone)");
    }

    #[test]
    fn the_peers_command_lists_each_list_with_its_last_check() {
        let home = super::super::test_dir("screen-peers");
        let settings = Settings {
            peers: vec!["/ip4/203.0.113.7/tcp/6884".into()],
            ..Settings::default()
        };
        let report = peers_report(MiningNetwork::Chipnet, &settings, &home, None);
        for expected in [
            "P2Pool peers on chipnet\n",
            "Seeds:\n  /dns4/p2poolv2-chipnet.realbitcoin.cash/tcp/6886  not checked yet\n",
            "Yours:\n  /ip4/203.0.113.7/tcp/6884  not checked yet\n",
            "Known (P2Pool was connected to them): none yet\n",
            "`pickaxe p2pool peers --check` checks them now.",
        ] {
            assert!(report.contains(expected), "{expected}: {report}");
        }
        assert!(peers_report(MiningNetwork::Mainnet, &settings, &home, None)
            .contains("Seeds: none yet (they come with Pickaxe releases)\n"));
        let dial = vec!["/ip4/203.0.113.7/tcp/6884".to_owned()];
        assert!(
            peers_report(MiningNetwork::Chipnet, &settings, &home, Some(&dial))
                .contains("Next start dials:\n  /ip4/203.0.113.7/tcp/6884\n")
        );
        assert!(peers_report(
            MiningNetwork::Chipnet,
            &Settings::default(),
            &home,
            Some(&[])
        )
        .contains("Next start dials: nobody"));
        std::fs::remove_dir_all(home).unwrap();
    }
}

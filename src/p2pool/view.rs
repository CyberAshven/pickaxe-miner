//! What: the pool screens of P2Pool's own terminal UI (Overview, Shares,
//! Miners, Blocks, Peers), drawn by the `p2poolv2_tui` crate from P2Pool's
//! repository and filled by Pickaxe from the node's API: its routes every 5 s
//! and its `/ws` feed of new shares and peers, only while the screens are
//! open. `p` opens them on the P2Pool screen and on the ASIC server's
//! dashboards while Pickaxe runs or joins P2Pool; `pickaxe p2pool view`
//! opens them for any node. Esc, p or q comes back. The desktop window draws
//! the same screens on its ASIC server's P2Pool page (`gui/p2pool.rs`).
//! Why: P2Pool's own view of the share chain, its miners, a miner's place in
//! the PPLNS window, the blocks found and the peers, one key away. Pickaxe
//! stays a user of P2Pool: it reads the API with GETs and draws P2Pool's
//! views; none of P2Pool's share chain code comes with them.
//! Look here if: a tab says a route failed, or the screens show another node.
use crate::config::MiningNetwork;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use p2poolv2_tui::model::{
    ChainInfo, FoundBlock, Hashrate, LiveEvent, Miner, Miners, Peer, PeerEvent, Share, Shares,
    Site, MAX_FOUND_BLOCKS, MAX_SHARE_CHAIN_PEERS,
};
use p2poolv2_tui::network::CashNetwork;
use p2poolv2_tui::remote::Remote;
use p2poolv2_tui::views::pool::{self, PoolScreen, MAX_SHARE_ROWS, POOL_TABS};
use serde::de::DeserializeOwned;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// How often the routes are read while the screens are open.
const REFRESH: Duration = Duration::from_secs(5);
/// The wait for each step of a request.
const TIMEOUT: Duration = Duration::from_secs(3);
/// The largest answer taken from a route.
const BODY_LIMIT: usize = 4 << 20;
/// The hashrate history and the recent shares asked for, as P2Pool's own
/// terminal UI asks for them.
const HASHRATE_WINDOW_SECS: u64 = 3_600;
const RECENT_SHARES: usize = 25;
/// Peer events kept from the live feed.
const LIVE_PEER_EVENTS: usize = 64;
/// The pause before the live feed connects again.
const LIVE_RETRY: Duration = Duration::from_secs(15);
/// How long a read of the live feed waits before checking for a close.
const LIVE_READ: Duration = Duration::from_secs(1);
/// The Miners tab in [`POOL_TABS`].
const MINERS_TAB: usize = 2;
/// The rows P2Pool's tab bar takes at the top of its screens.
const TAB_BAR_ROWS: u16 = 3;

/// The screens' tabs, in order.
pub const TABS: [&str; 5] = POOL_TABS;

/// Neighbouring cells of one row drawn in one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    pub text: String,
    pub style: ratatui::style::Style,
}

pub use crate::config::{p2pool_api_base as api_base, P2POOL_SAMPLE_API_PORT as SAMPLE_API_PORT};

/// The API of the P2Pool node Pickaxe runs (`pickaxe p2pool run`, or the ASIC
/// server's own P2Pool).
pub fn own_api() -> String {
    format!("http://127.0.0.1:{}", super::launch::API_PORT)
}

/// The API of a P2Pool node joined at `upstream` (`HOST:PORT`): at the port
/// of P2Pool's sample configuration on the same host.
pub fn joined_api(upstream: &str) -> Option<String> {
    let (host, _) = upstream.rsplit_once(':')?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return None;
    }
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    api_base(&format!("http://{host}:{SAMPLE_API_PORT}")).ok()
}

fn expected(network: MiningNetwork) -> CashNetwork {
    match network {
        MiningNetwork::Mainnet => CashNetwork::Mainnet,
        MiningNetwork::Chipnet => CashNetwork::Chipnet,
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// A query value: every byte but the unreserved ones as `%XX`.
fn query_value(value: &str) -> String {
    value
        .bytes()
        .map(|byte| match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                char::from(byte).to_string()
            }
            byte => format!("%{byte:02X}"),
        })
        .collect()
}

/// GETs `path` from the API at `base` and reads its JSON. Redirects stay on
/// the API's own host; a route that fails says why in a few words.
fn get_json<T: DeserializeOwned>(base: &str, path: &str) -> Result<T, String> {
    let route = path.split('?').next().unwrap_or(path);
    let (_, host) = crate::http::host_of(base)?;
    let on_host = |url: &str| match crate::http::host_of(url) {
        Ok((_, other)) if other.eq_ignore_ascii_case(&host) => Ok(()),
        _ => Err(format!("{route}: refusing a redirect away from {host}")),
    };
    let response = crate::http::fetch(
        &format!("{base}{path}"),
        &crate::http::Fetch {
            accept: "application/json",
            limit: BODY_LIMIT,
            timeout: TIMEOUT,
            etag: None,
            allowed: &on_host,
            progress: None,
        },
    )?;
    match response.status {
        200..=299 => {}
        401 | 403 => return Err(format!("{route} needs this node's API login")),
        404 => return Err(format!("{route} is not served by this P2Pool version")),
        status => return Err(format!("{route} answered HTTP {status}")),
    }
    if response.body.trim_ascii_start().first() == Some(&b'<') {
        return Err(format!(
            "{route} answered with a web page, not P2Pool's API"
        ));
    }
    serde_json::from_slice(&response.body)
        .map_err(|error| format!("{route} answered in an unexpected form: {error}"))
}

/// What the node's API answered, route by route, and its live feed.
struct Data {
    site: Remote<Site>,
    chain_info: Remote<ChainInfo>,
    hashrate: Remote<Hashrate>,
    shares: Remote<Shares>,
    miners: Remote<Miners>,
    miner: Remote<Miner>,
    found_blocks: Remote<Vec<FoundBlock>>,
    peers: Remote<Vec<Peer>>,
    /// From `/ws`, oldest first.
    live_shares: VecDeque<Share>,
    live_peer_events: VecDeque<PeerEvent>,
    live_error: Option<String>,
    /// The miner whose place in the PPLNS window `/miner` reads.
    miner_address: Option<String>,
}

impl Data {
    fn new(miner_address: Option<String>) -> Self {
        Self {
            site: Remote::Loading,
            chain_info: Remote::Loading,
            hashrate: Remote::Loading,
            shares: Remote::Loading,
            miners: Remote::Loading,
            miner: if miner_address.is_some() {
                Remote::Loading
            } else {
                Remote::Unconfigured
            },
            found_blocks: Remote::Loading,
            peers: Remote::Loading,
            live_shares: VecDeque::new(),
            live_peer_events: VecDeque::new(),
            live_error: None,
            miner_address,
        }
    }

    fn take(&mut self, event: LiveEvent) {
        match event {
            LiveEvent::Share(share) => {
                if self.live_shares.len() == MAX_SHARE_ROWS {
                    self.live_shares.pop_front();
                }
                self.live_shares.push_back(share);
            }
            LiveEvent::Peer(event) => {
                if self.live_peer_events.len() == LIVE_PEER_EVENTS {
                    self.live_peer_events.pop_front();
                }
                self.live_peer_events.push_back(event);
            }
        }
    }
}

fn lock(data: &Mutex<Data>) -> MutexGuard<'_, Data> {
    data.lock().unwrap_or_else(|error| error.into_inner())
}

/// Reads every route once, storing each answer as it comes.
fn read_routes(base: &str, data: &Mutex<Data>) {
    lock(data).site = Remote::from_result(get_json(base, "/network"));
    lock(data).chain_info = Remote::from_result(get_json(base, "/chain_info"));
    lock(data).hashrate = Remote::from_result(get_json(
        base,
        &format!("/hashrate?window={HASHRATE_WINDOW_SECS}"),
    ));
    lock(data).shares =
        Remote::from_result(get_json(base, &format!("/shares?num={RECENT_SHARES}")));
    lock(data).miners = Remote::from_result(get_json(base, "/miners?page=1"));
    let address = lock(data).miner_address.clone();
    if let Some(address) = address {
        let miner = Remote::from_result(get_json(
            base,
            &format!("/miner?address={}&limit=1", query_value(&address)),
        ));
        let mut data = lock(data);
        // A miner picked meanwhile waits for the next read.
        if data.miner_address.as_deref() == Some(address.as_str()) {
            data.miner = miner;
        }
    }
    lock(data).found_blocks = Remote::from_result(
        get_json::<Vec<FoundBlock>>(base, "/found_blocks").map(|mut blocks| {
            blocks.truncate(MAX_FOUND_BLOCKS);
            blocks
        }),
    );
    lock(data).peers =
        Remote::from_result(get_json::<Vec<Peer>>(base, "/peers").map(|mut peers| {
            peers.truncate(MAX_SHARE_CHAIN_PEERS);
            peers
        }));
}

/// `/ws` on the API at `base`.
fn live_url(base: &str) -> String {
    match base.strip_prefix("https://") {
        Some(rest) => format!("wss://{rest}/ws"),
        None => format!("ws://{}/ws", base.trim_start_matches("http://")),
    }
}

/// Follows the live feed until it ends or `stop` is set; why it ended.
fn follow_live(url: &str, data: &Mutex<Data>, stop: &AtomicBool) -> String {
    use tungstenite::stream::MaybeTlsStream;
    use tungstenite::Message;
    let mut socket = match crate::tls::websocket(url) {
        Ok((socket, _)) => socket,
        Err(error) => return error,
    };
    let stream = match socket.get_ref() {
        MaybeTlsStream::Rustls(tls) => tls.get_ref(),
        MaybeTlsStream::Plain(tcp) => tcp,
        _ => return "the live feed's connection is of an unknown kind".into(),
    };
    if stream.set_read_timeout(Some(LIVE_READ)).is_err() {
        return "the live feed cannot wait for frames".into();
    }
    for topic in ["shares", "peers"] {
        let subscribe = format!(r#"{{"action":"subscribe","topic":"{topic}"}}"#);
        if let Err(error) = socket.send(Message::text(subscribe)) {
            return format!("could not subscribe to {topic}: {error}");
        }
    }
    lock(data).live_error = None;
    while !stop.load(Ordering::Relaxed) {
        match socket.read() {
            Ok(Message::Text(text)) => {
                // A frame of another kind is skipped, as P2Pool's own UI does.
                if let Ok(event) = serde_json::from_str::<LiveEvent>(text.as_str()) {
                    lock(data).take(event);
                }
            }
            Ok(Message::Close(_)) => return "the node closed the live feed".into(),
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(error) => return format!("the live feed failed: {error}"),
        }
    }
    let _ = socket.close(None);
    String::new()
}

/// The threads that fill [`Data`] while the screens are open; they end
/// when this is dropped.
struct Feed {
    data: Arc<Mutex<Data>>,
    wake: mpsc::Sender<()>,
    stop: Arc<AtomicBool>,
}

impl Feed {
    fn start(base: String, miner_address: Option<String>) -> Result<Self, String> {
        let data = Arc::new(Mutex::new(Data::new(miner_address)));
        let stop = Arc::new(AtomicBool::new(false));
        let (wake, woken) = mpsc::channel();
        {
            let (base, data) = (base.clone(), data.clone());
            std::thread::Builder::new()
                .name("pickaxe-p2pool-api".into())
                .spawn(move || loop {
                    read_routes(&base, &data);
                    match woken.recv_timeout(REFRESH) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    }
                })
                .map_err(|error| format!("cannot read P2Pool's API: {error}"))?;
        }
        {
            let (data, stop) = (data.clone(), stop.clone());
            let url = live_url(&base);
            std::thread::Builder::new()
                .name("pickaxe-p2pool-live".into())
                .spawn(move || {
                    while !stop.load(Ordering::Relaxed) {
                        let reason = follow_live(&url, &data, &stop);
                        if stop.load(Ordering::Relaxed) {
                            return;
                        }
                        lock(&data).live_error = Some(reason);
                        let resume = std::time::Instant::now() + LIVE_RETRY;
                        while std::time::Instant::now() < resume {
                            if stop.load(Ordering::Relaxed) {
                                return;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                        }
                    }
                })
                .map_err(|error| format!("cannot follow P2Pool's live feed: {error}"))?;
        }
        Ok(Self { data, wake, stop })
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// What a key did on the screens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Stay,
    /// Esc, p or q: back to the screen that opened them.
    Back,
    /// Ctrl+C, which the screen that opened them handles as its own.
    Quit,
}

/// P2Pool's screens for one node, with the tab and miner picked.
pub struct Screens {
    api: String,
    expected: CashNetwork,
    /// What Esc returns to, for the hints; `None` when it quits.
    back: Option<&'static str>,
    tab: usize,
    miners_focused: bool,
    miners_selected: usize,
    /// Your payout address, picked first in the miners table.
    own: Option<String>,
    feed: Feed,
}

impl Screens {
    /// Opens the screens of the node whose API is at `api`, on `network`.
    /// `own` is your payout address, whose place in the PPLNS window shows
    /// first; `back` names the screen Esc returns to.
    pub fn open(
        api: &str,
        network: MiningNetwork,
        own: Option<&str>,
        back: Option<&'static str>,
    ) -> Result<Self, String> {
        let api = api_base(api)?;
        let own = own
            .map(str::trim)
            .filter(|own| !own.is_empty())
            .map(str::to_owned);
        Ok(Self {
            feed: Feed::start(api.clone(), own.clone())?,
            api,
            expected: expected(network),
            back,
            tab: 0,
            miners_focused: false,
            miners_selected: 0,
            own,
        })
    }

    /// The API these screens read.
    pub fn api(&self) -> &str {
        &self.api
    }

    /// The miners on this node, as the Miners tab lists them.
    pub fn miner_addresses(&self) -> Vec<String> {
        lock(&self.feed.data)
            .miners
            .ready()
            .map(|miners| {
                miners
                    .miners
                    .iter()
                    .map(|miner| miner.address.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    fn hints(&self) -> String {
        let back = match self.back {
            Some(screen) => format!("Esc/p  Back to {screen}"),
            None => "Esc/q  Quit".into(),
        };
        if self.miners_focused {
            return "↑/↓  Pick a miner · Enter  Its PPLNS window · Esc  Back to the tabs".into();
        }
        if self.tab == MINERS_TAB {
            format!("←/→  Tabs · Enter  Pick a miner · r  Refresh · {back}")
        } else {
            format!("←/→  Tabs · r  Refresh · {back}")
        }
    }

    pub fn draw(&self, frame: &mut ratatui::Frame<'_>) {
        use ratatui::layout::{Constraint, Layout};
        let areas =
            Layout::vertical([Constraint::Min(0), Constraint::Length(1)]).split(frame.area());
        self.draw_pool(frame, areas[0]);
        frame.render_widget(ratatui::widgets::Paragraph::new(self.hints()), areas[1]);
    }

    /// P2Pool's own views in `area`, without the key hints.
    fn draw_pool(&self, frame: &mut ratatui::Frame<'_>, area: ratatui::layout::Rect) {
        let data = lock(&self.feed.data);
        let count = data.miners.ready().map_or(0, |miners| miners.miners.len());
        pool::render(
            frame,
            area,
            &PoolScreen {
                tab: self.tab,
                expected: Some(self.expected),
                api_url: Some(&self.api),
                now: unix_now(),
                site: &data.site,
                chain_info: &data.chain_info,
                hashrate: &data.hashrate,
                shares: &data.shares,
                live_shares: &data.live_shares,
                miners: &data.miners,
                miners_focused: self.miners_focused,
                miners_selected: self.miners_selected.min(count.saturating_sub(1)),
                miner: &data.miner,
                found_blocks: &data.found_blocks,
                peers: &data.peers,
                live_peer_events: &data.live_peer_events,
                live_error: data.live_error.as_deref(),
            },
        );
    }

    // What: the open tab as rows of styled text, `width` cells wide and as
    // tall as its table (at least `height` rows), without P2Pool's tab bar.
    // Why: the window scrolls and has its own tabs, and draws P2Pool's views
    // rather than a second version of them.
    // Look here if: the window's P2Pool page starts with a cut border, or
    // misses rows the terminal shows.
    pub fn rows(&self, width: u16, height: u16) -> Vec<Vec<Run>> {
        use ratatui::{backend::TestBackend, Terminal};
        let height = self.table_rows().max(height).saturating_add(TAB_BAR_ROWS);
        let Ok(mut terminal) = Terminal::new(TestBackend::new(width, height));
        let Ok(_) = terminal.draw(|frame| self.draw_pool(frame, frame.area()));
        let buffer = terminal.backend().buffer();
        (TAB_BAR_ROWS..height)
            .map(|y| {
                let mut runs: Vec<Run> = Vec::new();
                for x in 0..width {
                    let cell = &buffer[(x, y)];
                    let style = cell.style();
                    match runs.last_mut() {
                        Some(run) if run.style == style => run.text.push_str(cell.symbol()),
                        _ => runs.push(Run {
                            text: cell.symbol().to_owned(),
                            style,
                        }),
                    }
                }
                runs
            })
            .collect()
    }

    /// The rows the open tab needs to show every entry it has: the entries
    /// (each list is bounded where it is read) and what is drawn around them.
    fn table_rows(&self) -> u16 {
        let data = lock(&self.feed.data);
        let count = |entries: usize, around: u16| {
            u16::try_from(entries)
                .unwrap_or(u16::MAX)
                .saturating_add(around)
        };
        match self.tab {
            1 => count(
                pool::merged_shares(&data.shares, &data.live_shares).len(),
                5,
            ),
            MINERS_TAB => count(data.miners.ready().map_or(0, |m| m.miners.len()), 13),
            3 => count(data.found_blocks.ready().map_or(0, Vec::len), 4),
            4 => count(data.peers.ready().map_or(0, Vec::len), 15),
            _ => 0,
        }
    }

    /// The open tab in [`TABS`].
    pub fn tab(&self) -> usize {
        self.tab
    }

    pub fn open_tab(&mut self, tab: usize) {
        self.tab = tab.min(TABS.len() - 1);
        self.miners_focused = false;
    }

    /// Whether the open tab lists the node's miners.
    pub fn on_miners(&self) -> bool {
        self.tab == MINERS_TAB
    }

    /// Reads every route again now.
    pub fn refresh(&self) {
        let _ = self.feed.wake.send(());
    }

    /// The miner whose place in the PPLNS window shows.
    pub fn shown_miner(&self) -> Option<String> {
        lock(&self.feed.data).miner_address.clone()
    }

    /// Shows the place of the miner at `address` in the PPLNS window.
    pub fn show_miner(&self, address: &str) {
        let mut data = lock(&self.feed.data);
        if data.miner_address.as_deref() != Some(address) {
            data.miner_address = Some(address.to_owned());
            data.miner = Remote::Loading;
        }
        drop(data);
        self.refresh();
    }

    /// Asks for the miner under the cursor's place in the PPLNS window.
    fn pick(&mut self, addresses: &[String]) {
        if let Some(address) = addresses.get(self.miners_selected) {
            self.show_miner(address);
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Step {
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            return Step::Quit;
        }
        let tabs = POOL_TABS.len();
        if self.miners_focused {
            let addresses = self.miner_addresses();
            let last = addresses.len().saturating_sub(1);
            match key.code {
                KeyCode::Up => self.miners_selected = self.miners_selected.saturating_sub(1),
                KeyCode::Down => self.miners_selected = (self.miners_selected + 1).min(last),
                KeyCode::PageUp => self.miners_selected = self.miners_selected.saturating_sub(10),
                KeyCode::PageDown => self.miners_selected = (self.miners_selected + 10).min(last),
                KeyCode::Home => self.miners_selected = 0,
                KeyCode::End => self.miners_selected = last,
                KeyCode::Enter => self.pick(&addresses),
                KeyCode::Esc => self.miners_focused = false,
                KeyCode::Char('p' | 'P' | 'q' | 'Q') => return Step::Back,
                _ => {}
            }
            return Step::Stay;
        }
        match key.code {
            KeyCode::Left | KeyCode::BackTab => self.tab = (self.tab + tabs - 1) % tabs,
            KeyCode::Right | KeyCode::Tab => self.tab = (self.tab + 1) % tabs,
            KeyCode::Char(digit @ '1'..='9') if (digit as usize - '1' as usize) < tabs => {
                self.tab = digit as usize - '1' as usize
            }
            KeyCode::Enter if self.tab == MINERS_TAB => {
                let addresses = self.miner_addresses();
                if !addresses.is_empty() {
                    // Your own row first, when it is on this node.
                    if let Some(own) = &self.own {
                        if let Some(at) = addresses.iter().position(|address| address == own) {
                            self.miners_selected = at;
                        }
                    }
                    self.miners_selected = self.miners_selected.min(addresses.len() - 1);
                    self.miners_focused = true;
                }
            }
            KeyCode::Char('r' | 'R') => self.refresh(),
            KeyCode::Esc | KeyCode::Char('p' | 'P' | 'q' | 'Q') => return Step::Back,
            _ => {}
        }
        Step::Stay
    }
}

/// `pickaxe p2pool view`: P2Pool's screens for the node at `api` until
/// Esc, q or Ctrl+C.
pub fn run(api: &str, network: MiningNetwork, own: Option<&str>) -> Result<(), String> {
    use crossterm::{
        event::{self, Event, KeyEventKind},
        execute,
        terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
    };
    use ratatui::{backend::CrosstermBackend, Terminal};
    let mut screens = Screens::open(api, network, own, None)?;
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
    loop {
        terminal
            .draw(|frame| screens.draw(frame))
            .map_err(|e| e.to_string())?;
        if !event::poll(Duration::from_millis(250)).map_err(|e| e.to_string())? {
            continue;
        }
        let Event::Key(key) = event::read().map_err(|e| e.to_string())? else {
            continue;
        };
        if key.kind == KeyEventKind::Press && screens.handle_key(key) != Step::Stay {
            return Ok(());
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    const PAYOUT: &str = "bchtest:qrpayoutexample";
    const OTHER: &str = "bchtest:qrothermineraddr";

    /// The answer a fake node gives to `path` (the query dropped).
    fn answer(path: &str) -> (u16, String) {
        let route = path.split('?').next().unwrap_or(path);
        let body = match route {
            "/network" => r#"{"network":"Bitcoin Cash chipnet","badge":"chipnet"}"#.to_owned(),
            "/chain_info" => r#"{"genesis_blockhash":"f7cf","chain_tip_height":4291,
                "total_work":"0x01669e","chain_tip_blockhash":"5866af","top_candidate_height":4291,
                "later_field":true}"#
                .to_owned(),
            "/hashrate" => r#"{"window_secs":3600,"pool_hashrate":3.2e12,"local_hashrate":3.3e12,
                "network_hashrate":5.1e12,"history":[{"time":1,"pool_hashrate":3.1e12}]}"#
                .to_owned(),
            "/shares" => format!(
                r#"{{"from_height":4290,"to_height":4291,"shares":[{{"blockhash":"aa11bb22",
                "prev_blockhash":"99","height":4291,"miner_bitcoin_address":"{PAYOUT}",
                "miner_address":"x","timestamp":1792735769,"bits":453567597,"uncles":[]}}]}}"#
            ),
            "/miners" => format!(
                r#"{{"miners_online":2,"workers_online":2,"total":2,"page":1,"pages":1,
                "page_size":25,"miners":[{{"address":"{OTHER}","workers":[],"accepted_work":9,
                "best_share":9,"last_share_at":1792735778}},{{"address":"{PAYOUT}","workers":[
                {{"name":"avalon","active":true,"accepted_work":31,"best_share":23,
                "last_share_at":1792735778}}],"accepted_work":31,"best_share":23,
                "last_share_at":1792735778,"payout_fraction":0.75}}]}}"#
            ),
            "/miner" => format!(
                r#"{{"address":"{PAYOUT}","address_type":"payout","anchor":"9f3b",
                "anchor_height":4307,"window":{{"newest_height":4208,"oldest_height":3950,
                "share_count":259,"weight":"21"}},"share_count":200,"uncle_count":18,
                "weight":"16","share_fraction":0.77,"payout_fraction":0.75,"shares":[]}}"#
            ),
            "/found_blocks" => format!(
                r#"[{{"bitcoin_height":329096,"bitcoin_blockhash":"0000abcd",
                "share_blockhash":"c1c1","bitcoin_time":1792731757,
                "miner_bitcoin_address":"{PAYOUT}"}}]"#
            ),
            "/peers" => return (401, String::new()),
            _ => return (404, String::new()),
        };
        (200, body)
    }

    /// A node on 127.0.0.1 answering every route as [`answer`] says, and
    /// the paths it was asked for.
    pub(crate) fn fake_node() -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = asked.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut request = Vec::new();
                let mut buffer = [0u8; 2048];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match stream.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&buffer[..read]),
                    }
                }
                let line = String::from_utf8_lossy(&request);
                let path = line.split_whitespace().nth(1).unwrap_or("/").to_owned();
                seen.lock().unwrap().push(path.clone());
                let (status, body) = answer(&path);
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\n\
                     Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
            }
        });
        (format!("http://127.0.0.1:{port}"), asked)
    }

    fn text(screens: &Screens) -> String {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 32)).unwrap();
        terminal.draw(|frame| screens.draw(frame)).unwrap();
        let buffer = terminal.backend().buffer().clone();
        (0..buffer.area.height)
            .map(|y| {
                (0..buffer.area.width)
                    .map(|x| buffer[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn wait_for(screens: &Screens, what: &str, test: impl Fn(&Data) -> bool) {
        let start = Instant::now();
        while !test(&lock(&screens.feed.data)) {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn api_addresses_are_http_without_logins_and_joined_nodes_use_the_sample_port() {
        assert_eq!(
            api_base(" http://127.0.0.1:46860/ ").unwrap(),
            "http://127.0.0.1:46860"
        );
        assert_eq!(
            api_base("https://pool.example/api").unwrap(),
            "https://pool.example/api"
        );
        assert!(api_base("127.0.0.1:46884").is_err());
        assert!(api_base("http://user:secret@pool.example").is_err());
        assert!(api_base("http://pool.example/?x=1").is_err());
        assert!(api_base("http://pool.example/a b").is_err());
        assert_eq!(
            joined_api("pool.example:3336").as_deref(),
            Some("http://pool.example:46884")
        );
        assert_eq!(
            joined_api("[2001:db8::7]:3336").as_deref(),
            Some("http://[2001:db8::7]:46884")
        );
        assert_eq!(joined_api("nohost"), None);
        assert_eq!(
            live_url("http://127.0.0.1:46884"),
            "ws://127.0.0.1:46884/ws"
        );
        assert_eq!(
            live_url("https://pool.example/api"),
            "wss://pool.example/api/ws"
        );
        assert_eq!(query_value("bchtest:qq9"), "bchtest%3Aqq9");
        assert_eq!(POOL_TABS[MINERS_TAB], "Miners");
        assert_eq!(
            masked("│ bchtest:qq9z…k3f │ bitcoincash:qpx"),
            "│ bchtest:<address> │ bitcoincash:<address>"
        );
    }

    // What: the window's rows are the terminal's without the tab bar and the
    // key hints, at least as tall as asked, and grow with the tab's table.
    // Look here if: rows, table_rows or TAB_BAR_ROWS changes, or the pinned
    // p2poolv2_tui changes the height of its tab bar.
    #[test]
    fn the_windows_rows_are_the_terminals_without_its_tab_bar() {
        let (api, _) = fake_node();
        let mut screens = Screens::open(&api, MiningNetwork::Chipnet, Some(PAYOUT), None).unwrap();
        wait_for(&screens, "the last route", |data| {
            !matches!(data.peers, Remote::Loading)
        });
        let text = |screens: &Screens, height| {
            screens
                .rows(100, height)
                .iter()
                .map(|row| row.iter().map(|run| run.text.as_str()).collect::<String>())
                .collect::<Vec<_>>()
        };
        for (tab, title) in [
            " Overview ",
            " Shares ",
            " Miners on",
            " Blocks found",
            " Share chain peers ",
        ]
        .into_iter()
        .enumerate()
        {
            screens.open_tab(tab);
            let rows = text(&screens, 24);
            assert_eq!(rows.len(), 24);
            assert!(rows[0].starts_with(&format!("┌{title}")), "{}", rows[0]);
            assert!(rows.iter().all(|row| !row.contains("Esc")), "{rows:?}");
            assert!(rows.iter().all(|row| row.chars().count() == 100));
        }
        // Every block shows, however short the page.
        screens.open_tab(3);
        for blocks in [1usize, 20, MAX_FOUND_BLOCKS] {
            {
                let mut data = lock(&screens.feed.data);
                let Remote::Ready(found) = &mut data.found_blocks else {
                    panic!("no blocks");
                };
                let one = found[0].clone();
                *found = (0..blocks)
                    .map(|index| FoundBlock {
                        bitcoin_height: 1_000 + index as u64,
                        ..one.clone()
                    })
                    .collect();
            }
            let rows = text(&screens, 1);
            assert_eq!(rows.len(), blocks + 4);
            for index in [0, blocks - 1] {
                let height = format!("1,{index:03}");
                assert!(rows.iter().any(|row| row.contains(&height)), "{height}");
            }
        }
        // A miner chosen by address, as with Enter on its row.
        screens.open_tab(MINERS_TAB);
        assert_eq!(screens.miner_addresses(), [OTHER, PAYOUT]);
        assert_eq!(screens.shown_miner().as_deref(), Some(PAYOUT));
        screens.show_miner(OTHER);
        assert_eq!(screens.shown_miner().as_deref(), Some(OTHER));
        screens.open_tab(usize::MAX);
        assert_eq!(screens.tab(), TABS.len() - 1);
    }

    // What: the screens read every route of a node's API, show P2Pool's own
    // tabs with what it answered (a route behind the login says so on its
    // own tab), and show your place in the PPLNS window first.
    // Look here if: Screens, read_routes or get_json changes, or the pinned
    // p2poolv2_tui changes its views.
    #[test]
    fn the_screens_show_what_the_api_answers_tab_by_tab() {
        let (api, asked) = fake_node();
        let mut screens = Screens::open(
            &api,
            MiningNetwork::Chipnet,
            Some(PAYOUT),
            Some("the dashboard"),
        )
        .unwrap();
        wait_for(&screens, "every route read", |data| {
            !matches!(data.peers, Remote::Loading) && !matches!(data.miner, Remote::Loading)
        });
        {
            let data = lock(&screens.feed.data);
            assert_eq!(
                data.chain_info
                    .ready()
                    .and_then(|info| info.chain_tip_height),
                Some(4291)
            );
            assert_eq!(data.miner.ready().map(|miner| miner.share_count), Some(200));
            assert_eq!(
                data.peers,
                Remote::Failed("/peers needs this node's API login".into())
            );
        }
        let asked = asked.lock().unwrap().clone();
        for path in [
            "/network",
            "/chain_info",
            "/hashrate?window=3600",
            "/shares?num=25",
            "/miners?page=1",
            "/miner?address=bchtest%3Aqrpayoutexample&limit=1",
            "/found_blocks",
            "/peers",
        ] {
            assert!(asked.iter().any(|seen| seen == path), "{path}: {asked:?}");
        }
        let overview = text(&screens);
        for expected in [
            "Overview",
            "Shares",
            "Miners",
            "Blocks",
            "Peers",
            "Bitcoin Cash chipnet",
            "4291",
            &format!("{api}/dashboard"),
            "←/→  Tabs · r  Refresh · Esc/p  Back to the dashboard",
        ] {
            assert!(overview.contains(expected), "{expected}:\n{overview}");
        }
        assert_eq!(screens.handle_key(key(KeyCode::Right)), Step::Stay);
        assert!(text(&screens).contains("4291"), "the shares tab");
        assert_eq!(screens.handle_key(key(KeyCode::Right)), Step::Stay);
        let miners = text(&screens);
        assert!(miners.contains("Enter  Pick a miner"), "{miners}");
        assert!(miners.contains("PPLNS window"), "{miners}");
        // Enter focuses the table on your own row (the second here).
        screens.handle_key(key(KeyCode::Enter));
        assert!(screens.miners_focused);
        assert_eq!(screens.miners_selected, 1);
        screens.handle_key(key(KeyCode::Up));
        screens.handle_key(key(KeyCode::Enter));
        assert_eq!(
            lock(&screens.feed.data).miner_address.as_deref(),
            Some(OTHER)
        );
        assert_eq!(screens.handle_key(key(KeyCode::Esc)), Step::Stay);
        assert!(!screens.miners_focused);
        screens.handle_key(key(KeyCode::Char('5')));
        assert!(text(&screens).contains("needs this node's API login"));
        assert_eq!(screens.handle_key(key(KeyCode::Left)), Step::Stay);
        assert_eq!(screens.tab, 3);
        for back in [KeyCode::Esc, KeyCode::Char('p'), KeyCode::Char('q')] {
            assert_eq!(screens.handle_key(key(back)), Step::Back, "{back:?}");
        }
        assert_eq!(
            screens.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            Step::Quit
        );
    }

    // What: a node on another network is named on the Overview, and one
    // that does not answer says so on every tab instead of failing.
    // Look here if: expected() or get_json's errors change.
    #[test]
    fn another_network_and_a_silent_node_are_shown_not_fatal() {
        let (api, _) = fake_node();
        let screens = Screens::open(&api, MiningNetwork::Mainnet, None, None).unwrap();
        wait_for(&screens, "the network", |data| data.site.ready().is_some());
        let shown = text(&screens);
        assert!(shown.contains("chipnet"), "{shown}");
        assert!(shown.contains("mainnet"), "{shown}");
        assert!(shown.contains("Esc/q  Quit"), "{shown}");
        assert_eq!(lock(&screens.feed.data).miner, Remote::Unconfigured);
        let closed = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = closed.local_addr().unwrap().port();
        drop(closed);
        let silent = Screens::open(
            &format!("http://127.0.0.1:{port}"),
            MiningNetwork::Chipnet,
            None,
            None,
        )
        .unwrap();
        wait_for(&silent, "a failure", |data| {
            matches!(data.chain_info, Remote::Failed(_))
        });
        assert!(text(&silent).contains("127.0.0.1"));
    }

    /// `text` with every CashAddr cut to its prefix, for printing.
    fn masked(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut rest = text;
        while let Some(at) = ["bitcoincash:", "bchtest:", "bchreg:"]
            .iter()
            .filter_map(|prefix| rest.find(prefix).map(|at| (at, prefix.len())))
            .min()
        {
            out.push_str(&rest[..at.0 + at.1]);
            out.push_str("<address>");
            rest = rest[at.0 + at.1..].trim_start_matches(|ch: char| {
                ch.is_ascii_alphanumeric() || ch == '…' || ch == '.'
            });
        }
        out.push_str(rest);
        out
    }

    // What: the live check: every tab filled from a running node's API, a
    // miner's PPLNS window picked from the table, and each screen printed
    // with its addresses cut. GETs and /ws only; the node is not changed.
    // Look here if: a release of P2Pool changes its routes.
    #[test]
    #[ignore = "reads a running P2Pool node: PICKAXE_P2POOL_API=http://127.0.0.1:46884"]
    fn live_node_fills_every_tab() {
        let api = std::env::var("PICKAXE_P2POOL_API").expect("PICKAXE_P2POOL_API required");
        let network = match std::env::var("PICKAXE_P2POOL_NETWORK").as_deref() {
            Ok("mainnet") => MiningNetwork::Mainnet,
            _ => MiningNetwork::Chipnet,
        };
        let mut screens = Screens::open(&api, network, None, Some("the dashboard")).unwrap();
        wait_for(&screens, "every route read", |data| {
            !matches!(data.peers, Remote::Loading)
        });
        // Give the live feed a moment to connect, or to say why not.
        std::thread::sleep(Duration::from_secs(3));
        for (tab, name) in POOL_TABS.iter().enumerate() {
            screens.tab = tab;
            println!("--- {name}\n{}", masked(&text(&screens)));
        }
        screens.tab = MINERS_TAB;
        screens.handle_key(key(KeyCode::Enter));
        screens.handle_key(key(KeyCode::Enter));
        wait_for(&screens, "the picked miner", |data| {
            !matches!(data.miner, Remote::Loading | Remote::Unconfigured)
        });
        println!("--- Miners, one picked\n{}", masked(&text(&screens)));
        let data = lock(&screens.feed.data);
        for (route, failed) in [
            ("/network", matches!(data.site, Remote::Failed(_))),
            ("/chain_info", matches!(data.chain_info, Remote::Failed(_))),
            ("/hashrate", matches!(data.hashrate, Remote::Failed(_))),
            ("/shares", matches!(data.shares, Remote::Failed(_))),
            ("/miners", matches!(data.miners, Remote::Failed(_))),
            ("/miner", matches!(data.miner, Remote::Failed(_))),
            (
                "/found_blocks",
                matches!(data.found_blocks, Remote::Failed(_)),
            ),
        ] {
            assert!(!failed, "{route} failed");
        }
        println!(
            "peers: {}; live feed: {}",
            match &data.peers {
                Remote::Ready(peers) => format!("{} listed", peers.len()),
                other => format!("{other:?}"),
            },
            data.live_error.as_deref().unwrap_or("connected")
        );
    }

    // What: the live feed subscribes to shares and peers and lists what the
    // node pushes; a route that answers a web page is named as such.
    // Look here if: follow_live, Data::take or get_json changes.
    #[test]
    fn the_live_feed_subscribes_and_keeps_pushed_shares_and_peers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut socket = tungstenite::accept(stream).unwrap();
            let mut topics = Vec::new();
            for _ in 0..2 {
                topics.push(socket.read().unwrap().into_text().unwrap().to_string());
            }
            for frame in [
                r#"{"topic":"Peer","data":{"peer_id":"12D3","status":"Connected"}}"#.to_owned(),
                "not json".to_owned(),
                format!(
                    r#"{{"topic":"Share","data":{{"blockhash":"live1","height":4300,
                    "miner_bitcoin_address":"{PAYOUT}","timestamp":1,"bits":453567597}}}}"#
                ),
            ] {
                socket.send(tungstenite::Message::text(frame)).unwrap();
            }
            let _ = socket.close(None);
            while socket.read().is_ok() {}
            topics
        });
        let data = Mutex::new(Data::new(None));
        let stop = AtomicBool::new(false);
        let reason = follow_live(&format!("ws://127.0.0.1:{port}/ws"), &data, &stop);
        assert_eq!(reason, "the node closed the live feed");
        assert_eq!(
            server.join().unwrap(),
            vec![
                r#"{"action":"subscribe","topic":"shares"}"#,
                r#"{"action":"subscribe","topic":"peers"}"#
            ]
        );
        let data = lock(&data);
        assert_eq!(data.live_peer_events.len(), 1);
        assert_eq!(
            data.live_shares.front().map(|share| share.height),
            Some(4300)
        );
        drop(data);
        let port = crate::http::tests::serve(vec![
            b"HTTP/1.1 200 OK\r\nContent-Length: 15\r\n\r\n<!doctype html>".to_vec(),
        ]);
        let page = get_json::<Site>(&format!("http://127.0.0.1:{port}"), "/network");
        assert_eq!(
            page.unwrap_err(),
            "/network answered with a web page, not P2Pool's API"
        );
    }
}

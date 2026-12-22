mod miners;
use crate::{
    backend::{BackendKind, DeviceSelection, GpuDevice},
    config::{
        ConnectionKind, MiningNetwork, MiningProfiles, MiningToken, RuntimeConfig, SavedConfig,
        SavedMode, SavedServer, SharedSources,
    },
    protocol::ProofRule,
    runtime::{RuntimeEvent, RuntimeSnapshot, RuntimeSupervisor, SupervisorState},
    search::GpuStatus,
};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen},
};
#[cfg(feature = "gui")]
pub(crate) use miners::label_event;
use miners::Tokens;
pub use miners::{
    run_electric, run_miners, sessions_shown_elsewhere, show_sessions_in, Miners, SessionView,
};
mod session_preferences;
use ratatui::{
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols,
    text::{Line, Span},
    widgets::{
        Axis, Block, Borders, Chart, Clear, Dataset, Gauge, GraphType, List, ListItem, Paragraph,
        Wrap,
    },
    Frame, Terminal, TerminalOptions, Viewport,
};
pub use session_preferences::remember_token_session;
// The setup as plain data, steered by the desktop window.
mod window;
use std::{
    collections::VecDeque,
    io::{self, Stdout},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
use window::Target;
pub use window::{
    EditView, ItemKind, Piece, PotView, SetupCommand, SetupDriver, SetupInput, SetupItem, SetupKey,
    SetupOutcome, SetupView, Tone,
};

const DRAW_INTERVAL: Duration = Duration::from_millis(200);
const STATUS_LOG_INTERVAL: Duration = Duration::from_secs(10);
const EVENT_POLL_INTERVAL: Duration = Duration::from_millis(50);
/// How often the setup reads the shown fee pot's balance again.
const POT_READ_INTERVAL: Duration = Duration::from_secs(30);
const EVENT_HISTORY_CAP: usize = 96;
/// Spacing of chart history samples.
const HISTORY_SAMPLE_INTERVAL: Duration = Duration::from_secs(5);
/// One hour of chart history.
const HISTORY_CAP: usize = 720;
/// Height of one stacked chart window: borders plus three plot rows.
const CHART_MIN_ROWS: u16 = 5;
/// Extra rows the bottom chart needs for the shared time axis.
const CHART_AXIS_ROWS: u16 = 2;
/// Height of the note shown for a metric the GPU does not report.
const CHART_NOTE_ROWS: u16 = 3;
/// Runtime rows (with borders) kept when charts need the space.
const RUNTIME_MIN_ROWS: u16 = 5;
const COMMAND_HISTORY_CAP: usize = 32;
const BENCHMARK_TERMINAL_WIDTH: u16 = 120;
const BENCHMARK_TERMINAL_HEIGHT: u16 = 40;

type PickaxeTerminal = Terminal<CrosstermBackend<Stdout>>;
/// Reads a fee pot's plain-BCH sats and the claims they pay.
type PotReader = fn(&RuntimeConfig, &std::path::Path) -> Result<(u64, u64), String>;
/// A fee pot's balance as read: sats and the claims it pays.
type PotBalance = Result<(u64, u64), String>;
/// Reads the balance of the pot mining will use and, when that
/// is the previous funded pot rather than the signed-claim pot, its address.
type PotChooser =
    fn(&RuntimeConfig, &std::path::Path) -> Result<((u64, u64), Option<String>), String>;

#[derive(Debug, Clone)]
pub struct SetupResult {
    pub config: RuntimeConfig,
    /// The GPUs to mine on.
    pub gpus: Vec<GpuDevice>,
    pub profile_name: String,
    /// The BCH ASIC server to start instead of GPU mining.
    pub server: Option<ServerSetup>,
    /// The ASIC server's options from the Advanced section.
    pub options: ServerOptions,
    /// ELECTRIC was chosen; its own session mines it.
    pub electric: bool,
    /// A hash split was chosen, with each token's share.
    pub split: Option<crate::hash_split::Shares>,
}

/// The ASIC server's options the setup's Advanced section
/// sets: listening ports, the start difficulty, backup pools, the pool
/// username, serving templates, Job Declaration and fallback pools.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerOptions {
    pub sv1_port: u16,
    pub sv2_port: u16,
    /// A pool join's SV2 door: SV2 devices connect through it while the
    /// server works at the remote pool; off, only SV1 devices connect.
    pub sv2_door: bool,
    /// `None` is the server's default.
    pub start_difficulty: Option<u64>,
    /// Backup pools for Join a pool, each a one-line SV2 address with its
    /// key, in failover order.
    pub backups: Vec<String>,
    /// The username at the pool; `None` is the payout address.
    pub pool_user: Option<String>,
    /// The port this node's templates are served on to SV2 pools and
    /// P2Pool; `None` serves none.
    pub template_port: Option<u16>,
    /// Join a pool declares this node's templates to the pool (SV2 Job
    /// Declaration); `None` mines the pool's own jobs.
    pub job_declaration: Option<crate::config::SavedDeclaration>,
    pub p2pool_prepare_api: Option<String>,
    /// The pool's second node, `stratum2+tcp://HOST:PORT/KEY`, which checks
    /// each payout answer the pool gives declared jobs; `None` checks none.
    pub jd_verify_node: Option<String>,
    /// The joined P2Pool node's API, for P2Pool's screens; `None` looks for
    /// it on the pool's host (see `p2pool_screens_api`).
    pub p2pool_api: Option<String>,
    /// The Job Declaration modes an ASIC pool accepts; `None` accepts none.
    pub accept_job_declaration: Option<crate::config::SavedAccept>,
    /// Pools solo mining falls back on while the node gives no work, each a
    /// one-line SV2 address with its key, in order.
    pub fallback_pools: Vec<String>,
    /// An ASIC-exclusive token solo mining mines instead of BCH, by name.
    pub asic_token: Option<String>,
    /// A GPU rig's name (`None`: the computer's), the port a
    /// GPU farm's or pool's rigs join on (`None`: no farm, or 3340 for a
    /// pool), and whether a farm's coordinator mines with its rigs only.
    pub rig_name: Option<String>,
    pub rig_port: Option<u16>,
    pub rigs_only: bool,
    /// The node's ZMQ block notices: `off` or tcp://HOST:PORT;
    /// `None` is bitcoin.conf's for a node on this computer.
    pub node_zmq: Option<String>,
}

impl Default for ServerOptions {
    fn default() -> Self {
        Self {
            sv1_port: DEFAULT_SV1_PORT,
            sv2_port: DEFAULT_SV2_PORT,
            sv2_door: false,
            start_difficulty: None,
            backups: Vec::new(),
            pool_user: None,
            template_port: None,
            job_declaration: None,
            p2pool_prepare_api: None,
            jd_verify_node: None,
            p2pool_api: None,
            accept_job_declaration: None,
            fallback_pools: Vec::new(),
            asic_token: None,
            rig_name: None,
            rig_port: None,
            rigs_only: false,
            node_zmq: None,
        }
    }
}

// What a GPU setup starts
// What: a GPU setup mines as a rig of its coordinator and the backup
// coordinators (with its rig name), coordinates rigs as a public GPU pool on
// its port, coordinates the operator's own rigs as a farm (mining here too
// unless rigs only), or mines alone.
// Why: main.rs hard-coded one coordinator, no rig name and port 3340, and
// nothing reached it from the Advanced section.
// Look here if: a GPU setup row has no effect when mining starts.
/// The port rigs join a GPU pool or farm on, unless set.
pub const DEFAULT_RIG_PORT: u16 = 3340;

/// What a GPU setup starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuLaunch {
    /// Mine as a rig of these coordinators (address and key), in order.
    Rig {
        coordinators: Vec<(String, String)>,
        name: Option<String>,
    },
    /// Coordinate rigs on this port: a public pool with its fee and fee
    /// address, or the operator's farm, mining here too unless rigs only.
    Rigs {
        port: u16,
        public: Option<(crate::donation::bch::BchDonation, Option<String>)>,
        rigs_only: bool,
    },
    /// Mine on this computer's GPUs alone.
    Alone,
}

/// The GPU launch a setup's server choice and options make; `None` for an
/// ASIC setup.
pub fn gpu_launch(server: Option<&ServerSetup>, options: &ServerOptions) -> Option<GpuLaunch> {
    Some(match server {
        Some(ServerSetup::JoinGpuPool { address, key }) => {
            let mut coordinators = vec![(address.clone(), key.clone())];
            coordinators.extend(options.backups.iter().filter_map(|backup| {
                match crate::stratum_v2::split_pool_address(backup) {
                    Ok((address, Some(key))) => Some((address, key)),
                    _ => None,
                }
            }));
            GpuLaunch::Rig {
                coordinators,
                name: options.rig_name.clone(),
            }
        }
        Some(ServerSetup::GpuPool { fee, address }) => GpuLaunch::Rigs {
            port: options.rig_port.unwrap_or(DEFAULT_RIG_PORT),
            public: Some((*fee, address.clone())),
            rigs_only: true,
        },
        Some(_) => return None,
        None => match options.rig_port {
            Some(port) => GpuLaunch::Rigs {
                port,
                public: None,
                rigs_only: options.rigs_only,
            },
            None => GpuLaunch::Alone,
        },
    })
}

// ASIC-exclusive tokens in the setup
// What: the setup lists the network's ASIC-exclusive tokens (none is
// registered yet, so it says so), and with one chosen, solo mining mines it
// instead of BCH with no node: a token row, the token's donation (never below
// its minimum) and a warning when the token keeps the block version fixed.
// Why: the server could mine a token (S26) but the setup could not choose
// one.
// Look here if: the token list, its rows or the token server's start change.
/// An ASIC-exclusive token the setup offers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AsicToken {
    pub name: &'static str,
    /// The share of mining work its donation takes unless the miner
    /// changes it (down to 0%).
    pub donation_default: crate::donation::TokenDonation,
    /// It keeps the block version fixed, which most current ASICs cannot
    /// mine at full speed.
    pub fixed_version: bool,
}

/// The ASIC-exclusive tokens registered on `network`: none yet.
fn registered_asic_tokens(network: MiningNetwork) -> Vec<AsicToken> {
    #[cfg(feature = "stratum-v2")]
    {
        crate::stratum_v2::merge::registry::header_tokens(network)
            .iter()
            .map(|token| AsicToken {
                name: token.name,
                donation_default: token.donation_default,
                fixed_version: token.params.version
                    == crate::stratum_v2::merge::safa::VersionRule::Fixed,
            })
            .collect()
    }
    #[cfg(not(feature = "stratum-v2"))]
    {
        let _ = network;
        Vec::new()
    }
}

// The setup's ASIC server as its command line
// What: an ASIC setup (solo, joining a pool, or an ASIC pool) becomes the
// `stratum-v2 serve` command it starts, with the Advanced section's values:
// the ports, the start difficulty, backup pools, the pool username, serving
// templates, Job Declaration (joining) or accepting it (a pool), and
// fallback pools (solo).
// Why: the mapping lived in main.rs, where no test reached it, and the new
// rows had to reach the server.
// Look here if: a setup row has no effect on the server it starts.
/// The `stratum-v2 serve` command an ASIC setup starts; `None` for the GPU
/// setups, which start as a coordinator or a rig.
pub fn asic_serve_command(
    server: &ServerSetup,
    options: &ServerOptions,
) -> Option<crate::cli::StratumV2Command> {
    let mut pool_tag = None;
    // P2Pool's identity, or your own P2Pool node.
    let mut upstream_user = options.pool_user.clone();
    // A Non-custodial Pool and P2Pool v2 run it too.
    let own_p2pool = matches!(
        server,
        ServerSetup::OwnP2Pool | ServerSetup::P2PoolPool { .. }
    );
    // The pool, then the backup pools, each with its key in its address.
    let pools = |address: &String, key: &String| {
        let main = if address.contains("://") || key.is_empty() {
            address.clone()
        } else {
            format!("stratum2+tcp://{address}/{key}")
        };
        let mut upstream = vec![main];
        upstream.extend(options.backups.iter().cloned());
        upstream
    };
    let (upstream, public, pool_fee, pool_fee_mode, pool_fee_address) = match server {
        ServerSetup::Solo | ServerSetup::OwnP2Pool => (Vec::new(), false, None, None, None),
        ServerSetup::JoinPool { address, key } => (pools(address, key), false, None, None, None),
        ServerSetup::JoinP2Pool {
            address,
            key,
            identity,
        } => {
            upstream_user = Some(identity.clone());
            (pools(address, key), false, None, None, None)
        }
        ServerSetup::Public {
            fee,
            mode,
            address,
            tag,
        } => {
            pool_tag = tag.clone();
            (Vec::new(), true, Some(*fee), Some(*mode), address.clone())
        }
        // P2Pool pays the fee in each block's coinbase.
        ServerSetup::P2PoolPool {
            fee, address, tag, ..
        } => {
            pool_tag = tag.clone();
            (
                Vec::new(),
                true,
                Some(*fee),
                Some(crate::donation::bch::FeeMode::Coinbase),
                address.clone(),
            )
        }
        ServerSetup::GpuPool { .. } | ServerSetup::JoinGpuPool { .. } => return None,
    };
    // Your own P2Pool node is a pool on this computer: no templates here,
    // and the pool sets the difficulty. Its fallback pools take over while
    // P2Pool is down.
    let joining = !upstream.is_empty() || own_p2pool;
    let solo = !joining && !public;
    let everywhere = |port: u16| std::net::SocketAddr::from(([0, 0, 0, 0], port));
    // A public P2Pool node can accept prepared declarations.
    let job_declaration = options
        .job_declaration
        .filter(|_| {
            matches!(
                server,
                ServerSetup::JoinPool { .. } | ServerSetup::JoinP2Pool { .. }
            )
        })
        .map(|mode| match mode {
            crate::config::SavedDeclaration::Full => crate::cli::JobDeclarationMode::Full,
            crate::config::SavedDeclaration::Coinbase => crate::cli::JobDeclarationMode::Coinbase,
            crate::config::SavedDeclaration::FullRequired => {
                crate::cli::JobDeclarationMode::FullRequired
            }
            crate::config::SavedDeclaration::CoinbaseRequired => {
                crate::cli::JobDeclarationMode::CoinbaseRequired
            }
        });
    Some(crate::cli::StratumV2Command::Serve {
        // What: the SV2 port a setup passes on: wherever this server serves
        // work of its own (solo, a public pool, a pool's P2Pool, Job
        // Declaration at a pool), and Join a pool's door to the remote
        // pool once it is opened. A join that only relays (a pool, a P2Pool
        // node, your own P2Pool node) passes none and binds --sv1-listen
        // alone.
        // Why: an explicit --listen opens the SV2 door wherever this server
        // relays work, so a join setup passes the port only once its door is
        // chosen; emitting it unconditionally would open a door on every
        // interface that nobody asked for. Under Job Declaration the server
        // builds the jobs and its SV2 devices connect at this port, as
        // before the door existed.
        // Look here if: a join setup passes --listen without wanting a
        // door, or a serving mode (Job Declaration included) stops passing
        // it.
        // The door is the pool join's alone: a door chosen there and left
        // set when the setup moves to your own P2Pool node opens nothing.
        listen: (!joining
            || public
            || job_declaration.is_some()
            || (options.sv2_door && !upstream.is_empty()))
        .then(|| everywhere(options.sv2_port)),
        sv1_listen: Some(everywhere(options.sv1_port)),
        donation: None,
        upstream_user: upstream_user.filter(|_| !upstream.is_empty()),
        upstream,
        upstream_key: Vec::new(),
        own_p2pool,
        service: false,
        public,
        pool_fee,
        pool_fee_mode,
        pool_fee_address,
        pool_tag,
        // The start difficulty is where a device's difficulty starts: at a
        // joined pool it becomes the pool's first difficulty for translated
        // devices, and a P2Pool node (yours or one you join) sets its own.
        start_difficulty: options
            .start_difficulty
            .filter(|_| !own_p2pool && !matches!(server, ServerSetup::JoinP2Pool { .. })),
        merge_test_token: None,
        // The setup never offers tSAFA.
        safa_deployment: None,
        claim_delay: None,
        // Templates come from this server's own node; a token has none.
        tp_listen: options
            .template_port
            .filter(|_| !joining && options.asic_token.is_none())
            .map(everywhere),
        accept_job_declaration: options
            .accept_job_declaration
            .filter(|_| public && !own_p2pool)
            .map(|mode| match mode {
                crate::config::SavedAccept::Full => crate::cli::AcceptJobDeclaration::Full,
                crate::config::SavedAccept::Coinbase => crate::cli::AcceptJobDeclaration::Coinbase,
                crate::config::SavedAccept::Both => crate::cli::AcceptJobDeclaration::Both,
            }),
        job_declaration,
        template_provider: Vec::new(),
        p2pool_prepare_api: options.p2pool_prepare_api.clone().filter(|_| {
            matches!(server, ServerSetup::JoinP2Pool { .. }) && options.job_declaration.is_some()
        }),
        // A pool's second node checks the pool's payout answers; P2Pool
        // prepares its payouts over HTTP instead.
        jd_verify_node: options.jd_verify_node.clone().filter(|_| {
            matches!(server, ServerSetup::JoinPool { .. }) && options.job_declaration.is_some()
        }),
        // P2Pool's screens: left out, a joined P2Pool node's API follows from
        // its address (see `p2pool_screens_api`).
        p2pool_api: options
            .p2pool_api
            .clone()
            .filter(|_| matches!(server, ServerSetup::JoinP2Pool { .. })),
        fallback_pool: if (solo && options.asic_token.is_none()) || own_p2pool {
            options.fallback_pools.clone()
        } else {
            Vec::new()
        },
        asic_token: options.asic_token.clone().filter(|_| solo),
        asic_test_token: None,
    })
}

/// The ASIC server's defaults, as its command line has them.
const DEFAULT_SV1_PORT: u16 = 3333;
const DEFAULT_SV2_PORT: u16 = 3336;
const DEFAULT_START_DIFFICULTY: u64 = 4096;
const MAX_START_DIFFICULTY: u64 = 1 << 48;
const MAX_BACKUPS: usize = 8;

/// Pools typed on one line (split on spaces or commas), each a
/// one-line SV2 address with its key, at most 8: backup or fallback pools.
fn pool_list(value: &str, what: &str) -> Result<Vec<String>, String> {
    let pools: Vec<String> = value
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect();
    if pools.len() > MAX_BACKUPS {
        return Err(format!("use at most {MAX_BACKUPS} {what}s"));
    }
    for pool in &pools {
        if crate::stratum_v2::split_pool_address(pool)?.1.is_none() {
            return Err(format!("give each {what} as stratum2+tcp://HOST:PORT/KEY"));
        }
    }
    Ok(pools)
}

/// The start difficulty one step down (half) or up (double),
/// within 1 to 2^48; the default reads as `None`.
fn step_difficulty(current: Option<u64>, up: bool) -> Option<u64> {
    let now = current.unwrap_or(DEFAULT_START_DIFFICULTY);
    let next = if up {
        now.saturating_mul(2).min(MAX_START_DIFFICULTY)
    } else {
        (now / 2).max(1)
    };
    Some(next).filter(|difficulty| *difficulty != DEFAULT_START_DIFFICULTY)
}

/// The server setup starts: the ASIC server solo on the miner's own node,
/// SV1 devices at someone's pool, a public ASIC pool, or a public GPU pool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerSetup {
    Solo,
    JoinPool {
        address: String,
        key: String,
    },
    /// Join someone's BCH P2Pool node (`HOST:PORT` and its
    /// key); `identity` names the payout and its share address
    /// (`<payout>,p2p=<share address>`), which P2Pool pays shares to.
    JoinP2Pool {
        address: String,
        key: String,
        identity: String,
    },
    /// Your own BCH P2Pool node, which the server installs,
    /// updates and runs with your node.
    OwnP2Pool,
    /// A Public Solo Endpoint: others mine Solo through your server and
    /// each keeps the blocks they find; your fee.
    Public {
        fee: crate::donation::bch::BchDonation,
        mode: crate::donation::bch::FeeMode,
        /// `None` is the payout address.
        address: Option<String>,
        /// The pool's name in its blocks' coinbase; `None` writes none.
        tag: Option<String>,
    },
    /// A Non-custodial Pool (`standalone`: P2Pool on its
    /// own share chain, alone) or P2Pool v2 (linked with other P2Pool
    /// servers): people on your server share every block by their work.
    /// The fee is paid in the coinbase, at most 10%; `tag` is P2Pool's
    /// pool signature, which P2Pool cuts to what its node line leaves, at
    /// least 24 characters.
    P2PoolPool {
        fee: crate::donation::bch::BchDonation,
        /// `None` is the payout address.
        address: Option<String>,
        tag: Option<String>,
        standalone: bool,
    },
    /// This computer's GPUs join someone's GPU pool or farm as
    /// a rig of its coordinator (`HOST:PORT` and the coordinator's key).
    JoinGpuPool {
        address: String,
        key: String,
    },
    /// A public GPU pool: this computer coordinates other people's rigs,
    /// each mining for its own address; the fee is a share of each rig's
    /// mining time, since a token claim pays one address.
    GpuPool {
        fee: crate::donation::bch::BchDonation,
        /// `None` is the payout address.
        address: Option<String>,
    },
}

/// Choices a profile keeps beside its saved settings, by
/// profile name, in `profile-choices.json` next to the profiles. The
/// profiles file stays one every build reads (its records reject unknown
/// fields); a build without these choices opens the profile without them.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct ProfileChoices {
    electric_pot_mode: crate::config::ElectricPotMode,
    /// The pot mode was chosen explicitly. Earlier files also
    /// saved `signed` as the default, so `signed` alone stays the default.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    electric_pot_chosen: bool,
    token_donations: std::collections::BTreeMap<String, crate::donation::TokenDonation>,
    /// The pool to join is a BCH P2Pool node.
    p2pool: bool,
    /// With P2Pool: your own P2Pool node, run with your node.
    own_p2pool: bool,
    /// The GPUs mine ELECTRIC instead of the profile's token.
    electric: bool,
    /// A hash split instead of one token: each token's share as
    /// `TOKEN=PERCENT`, as `pickaxe split --share` takes them.
    split: Vec<String>,
}

impl ProfileChoices {
    /// The explicitly chosen pot mode, `None` for the default.
    fn electric_pot(&self) -> Option<crate::config::ElectricPotMode> {
        (self.electric_pot_chosen
            || self.electric_pot_mode != crate::config::ElectricPotMode::Signed)
            .then_some(self.electric_pot_mode)
    }

    fn path(profiles: &Path) -> PathBuf {
        profiles.with_file_name("profile-choices.json")
    }

    /// Every profile's choices; none when the file is missing or unreadable.
    fn load(profiles: &Path) -> std::collections::BTreeMap<String, Self> {
        std::fs::read_to_string(Self::path(profiles))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    /// Keeps `name`'s choices (removes them when they are the defaults).
    fn save(profiles: &Path, name: &str, choices: &Self) -> Result<(), String> {
        let mut all = Self::load(profiles);
        if *choices == Self::default() {
            if all.remove(name).is_none() {
                return Ok(());
            }
        } else {
            all.insert(name.to_owned(), choices.clone());
        }
        Self::write(profiles, &all)
    }

    /// Moves `old`'s choices to the renamed profile `new`, or drops them
    /// with a deleted profile (`None`).
    fn rename(profiles: &Path, old: &str, new: Option<&str>) -> Result<(), String> {
        let mut all = Self::load(profiles);
        let Some(choices) = all.remove(old) else {
            return Ok(());
        };
        if let Some(new) = new {
            all.insert(new.to_owned(), choices);
        }
        Self::write(profiles, &all)
    }

    fn write(
        profiles: &Path,
        all: &std::collections::BTreeMap<String, Self>,
    ) -> Result<(), String> {
        let text = serde_json::to_string_pretty(all).map_err(|error| error.to_string())?;
        crate::config::write_private_atomic(&Self::path(profiles), text.as_bytes())
            .map_err(|error| format!("save profile choices: {error}"))
    }

    /// What the profile list shows instead of the saved token, if anything:
    /// "ELECTRIC", or the split's shares ("Hash split PHOTON 80% · ELECTRIC
    /// 20%").
    fn token_label(&self) -> Option<String> {
        if self.electric {
            return Some("ELECTRIC".into());
        }
        (!self.split.is_empty()).then(|| {
            let shares: Vec<String> = self
                .split
                .iter()
                .map(|pair| match pair.split_once('=') {
                    Some((token, share)) => format!("{token} {share}%"),
                    None => pair.clone(),
                })
                .collect();
            format!("Hash split {}", shares.join(" · "))
        })
    }
}

// Your P2Pool peers in the setup
// What: P2Pool v2's Peers row edits the peers of your own (P2Pool's
// `settings.json` beside the configuration, as `pickaxe p2pool set --peer`
// keeps them), each checked as P2Pool dials it, and says how many seeds
// this build carries ("no seeds yet" while the lists are empty).
// Look here if: the Peers row and `pickaxe p2pool peers` disagree.
/// P2Pool's home beside the profiles (`p2pool::home` of the configuration
/// they sit beside).
fn p2pool_home(profiles: &Path) -> PathBuf {
    profiles.with_file_name("p2pool")
}

/// Your P2Pool peers; none when P2Pool's settings cannot be read.
fn load_p2pool_peers(profiles: &Path) -> Vec<String> {
    #[cfg(feature = "stratum-v2")]
    {
        crate::p2pool::Settings::load(&p2pool_home(profiles))
            .map(|settings| settings.peers)
            .unwrap_or_default()
    }
    #[cfg(not(feature = "stratum-v2"))]
    {
        let _ = profiles;
        Vec::new()
    }
}

/// Keeps `peers` as your P2Pool peers, P2Pool's other settings unchanged.
fn save_p2pool_peers(profiles: &Path, peers: &[String]) -> Result<(), String> {
    #[cfg(feature = "stratum-v2")]
    {
        let home = p2pool_home(profiles);
        let mut settings = crate::p2pool::Settings::load(&home)?;
        if settings.peers == peers {
            return Ok(());
        }
        settings.peers = peers.to_vec();
        settings.save(&home)
    }
    #[cfg(not(feature = "stratum-v2"))]
    {
        let _ = (profiles, peers);
        Ok(())
    }
}

/// Peers typed on one line (split on spaces or commas), each a P2P address
/// P2Pool can dial, at most 64.
fn parse_p2pool_peers(value: &str) -> Result<Vec<String>, String> {
    let mut peers: Vec<String> = Vec::new();
    for peer in value
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|text| !text.is_empty())
    {
        #[cfg(feature = "stratum-v2")]
        let dialable = crate::p2pool::peers::is_dial_address(peer);
        #[cfg(not(feature = "stratum-v2"))]
        let dialable = false;
        if !dialable {
            return Err(format!(
                "{peer}: give a P2P address such as /ip4/203.0.113.7/tcp/6884 or \
                 /dns4/pool.example.com/tcp/6884"
            ));
        }
        if !peers.iter().any(|kept| kept == peer) {
            peers.push(peer.to_owned());
        }
    }
    if peers.len() > 64 {
        return Err("use at most 64 peers".into());
    }
    Ok(peers)
}

/// The seeds this build's P2Pool dials first on `network`.
fn p2pool_seed_count(network: MiningNetwork) -> usize {
    #[cfg(feature = "stratum-v2")]
    {
        crate::p2pool::peers::seeds(network).len()
    }
    #[cfg(not(feature = "stratum-v2"))]
    {
        let _ = network;
        0
    }
}

/// The profile Start last started, by name, kept beside the profiles
/// (`last-profile.txt`), so `pickaxe gui --start` starts it again.
fn last_profile_path(profiles: &Path) -> PathBuf {
    profiles.with_file_name("last-profile.txt")
}

/// The profile Start last started; none when it was never saved.
fn last_profile(profiles: &Path) -> Option<String> {
    let name = std::fs::read_to_string(last_profile_path(profiles)).ok()?;
    Some(name.trim().to_owned()).filter(|name| !name.is_empty())
}

fn save_last_profile(profiles: &Path, name: &str) -> Result<(), String> {
    crate::config::write_private_atomic(&last_profile_path(profiles), name.as_bytes())
        .map_err(|error| format!("save the last profile started: {error}"))
}

#[derive(Default, Clone)]
pub struct SetupOverrides {
    pub network: Option<MiningNetwork>,
    pub token: Option<String>,
    pub intensity: Option<u8>,
    pub fulcrum: Option<String>,
    pub node_rpc: Option<String>,
    pub source: Option<String>,
    /// GPUs chosen on the command line, as (engine, ordinal) pairs.
    pub gpus: Option<Vec<(BackendKind, u32)>>,
}

impl SetupOverrides {
    fn apply(&self, config: &mut RuntimeConfig) -> Result<(), String> {
        if let Some(network) = self.network {
            config.set_network(network);
        }
        if let Some(token) = &self.token {
            config.set_token(token)?;
        }
        if let Some(intensity) = self.intensity {
            config.set_intensity(intensity)?;
        }
        if let Some(url) = &self.fulcrum {
            config.set_fulcrum_url(url)?;
        }
        if let Some(url) = &self.node_rpc {
            config.set_node_url(url)?;
        }
        if let Some(source) = &self.source {
            config.set_source(source)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupStep {
    Profiles,
    Hardware,
    Network,
    Token,
    Settings,
    Connections,
    /// The GPU list, opened from the Settings page.
    Gpus,
    /// The Tailscale network's computers, opened from a
    /// connection list.
    TailscalePeers,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MiningMode {
    Gpu,
    Asic,
    /// Run a pool for other miners.
    Pool,
}

/// An ASIC's work goes to the miner's own node, or to a pool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AsicMining {
    Solo,
    JoinPool,
}

/// The kind of pool to join: a normal SV2 pool, or P2Pool
/// (someone's P2Pool node, or your own P2Pool v2 node).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolKind {
    Normal,
    P2PoolV2,
}

// What: Run a pool → ASIC pool runs one of three modes, by the owner's
// names: a Public Solo Endpoint (`serve --public`), a Non-custodial Pool
// (`serve --own-p2pool --public --p2pool-standalone`) or P2Pool v2
// (`serve --own-p2pool --public`). The P2Pool modes take a coinbase fee of
// at most 10%, a pool signature (P2Pool cuts it to fit its tag), the
// P2Pool donation, fallback pools and, linked, your peers.
// Why: the server ran them (Pool modes) but the setup still said "P2Pool
// v2 (coming soon)".
// Look here if: a mode's rows, hint or started server change.
/// What Run a pool → ASIC pool runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PoolMode {
    /// Others mine Solo through your server; each keeps their own blocks.
    PublicSolo,
    /// People on your server share every block by their work: P2Pool runs
    /// inside, on its own share chain, alone.
    NonCustodial,
    /// The same, linked with other P2Pool servers.
    P2PoolV2,
}

impl PoolMode {
    const ALL: [Self; 3] = [Self::PublicSolo, Self::NonCustodial, Self::P2PoolV2];

    fn name(self) -> &'static str {
        match self {
            Self::PublicSolo => "Public Solo Endpoint",
            Self::NonCustodial => "Non-custodial Pool",
            Self::P2PoolV2 => "P2Pool v2",
        }
    }

    /// What differs, in a few words.
    fn hint(self) -> &'static str {
        match self {
            Self::PublicSolo => {
                "others mine Solo through your server; each miner keeps their own blocks"
            }
            Self::NonCustodial => {
                "miners share every block by their work; P2Pool on your server alone"
            }
            Self::P2PoolV2 => {
                "miners share every block by their work; linked with other P2Pool servers"
            }
        }
    }

    /// What Start says.
    fn start(self) -> &'static str {
        match self {
            Self::PublicSolo => "Start the Public Solo Endpoint",
            Self::NonCustodial => "Start the Non-custodial Pool",
            Self::P2PoolV2 => "Start P2Pool v2",
        }
    }

    /// P2Pool runs inside.
    fn p2pool(self) -> bool {
        self != Self::PublicSolo
    }

    fn step(self, forward: bool) -> Self {
        let index = Self::ALL.iter().position(|mode| *mode == self).unwrap_or(0);
        let count = Self::ALL.len();
        Self::ALL[(index + if forward { 1 } else { count - 1 }) % count]
    }
}

/// P2Pool's own limits on its donation and on your fee
/// (10%), and its default donation (1%,
/// `p2pool::launch::DEFAULT_DONATION_BPS`). P2Pool fits the pool name
/// itself.
const P2POOL_MAX_BPS: u16 = 1_000;
const P2POOL_DONATION_DEFAULT_BPS: u16 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SetupAction {
    Continue,
    Complete,
    Cancel,
}

/// One row of the settings page. Rows never change each other's options.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingsRow {
    /// Saved profiles can change network before mining starts.
    Network,
    /// The token, which a saved profile can change here.
    Token,
    Gpu,
    AsicTarget,
    /// Solo or join a pool; the pool's kind, address and key;
    /// a public pool's fee, its source and its address.
    Mining,
    PoolKind,
    /// Run a pool → ASIC pool's mode.
    PoolMode,
    PoolAddress,
    PoolKey,
    P2PoolApi,
    /// Join a pool's second node, which checks the pool's payouts.
    VerifyNode,
    /// The joined P2Pool node's API, which P2Pool's screens read.
    P2PoolScreens,
    PoolFee,
    FeeFrom,
    FeeAddress,
    /// The pool's name in its blocks.
    PoolName,
    /// The Advanced section's header; Enter or Left/Right opens
    /// and closes it. Its rows follow it while it is open.
    Advanced,
    /// The BCH donation, shared by merge-mined tokens.
    Donation,
    StartDifficulty,
    Sv1Port,
    Sv2Port,
    /// Serving this node's templates to SV2 pools and P2Pool.
    Templates,
    /// The node's ZMQ block notices.
    NodeZmq,
    /// Your own P2Pool's: the node's P2P address (with
    /// block notices off), P2Pool's own donation, and your peers (linked).
    NodeP2p,
    P2PoolDonation,
    Peers,
    /// Backup pools for Join a pool, in failover order.
    Backups,
    /// The username at the pool (the payout address by default).
    PoolUser,
    /// Join a pool with this node's templates (SV2 Job
    /// Declaration): off, Full-Template or Coinbase-only.
    JobDeclaration,
    /// Solo mining's pools to fall back on, in order.
    FallbackPools,
    /// An ASIC pool accepting its miners' own templates.
    AcceptJd,
    /// The ASIC-exclusive token mined instead of BCH, and its
    /// donation (in the GPU modes, the GPU token's).
    AsicToken,
    TokenDonation,
    /// The port a GPU farm's or pool's rigs join on, whether a
    /// farm's coordinator mines with its rigs only, and a rig's name.
    RigPort,
    RigsOnly,
    RigName,
    Address,
    Intensity,
    /// One token's share of the GPUs in a hash split, by its
    /// index in the split's token list.
    Share(u8),
    Fulcrum,
    Node,
    ProfileName,
    /// Pickaxe's own updates (on, notify or off), at the end of every
    /// mode's Advanced section; saved for the app, not the profile.
    AutoUpdate,
    Start,
}

/// The text field being typed into, if any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextField {
    ProfileRename,
    Address,
    ProfileName,
    Connection,
    PoolAddress,
    PoolKey,
    P2PoolApi,
    VerifyNode,
    P2PoolScreens,
    FeeAddress,
    PoolName,
    /// The Advanced section's text rows.
    StartDifficulty,
    Sv1Port,
    Sv2Port,
    Backups,
    PoolUser,
    FallbackPools,
    RigPort,
    RigName,
    /// Another computer to search, and a saved node's cookie
    /// file.
    Computer,
    CookieFile,
    /// The node's ZMQ block notices.
    NodeZmq,
    /// The node's P2P address and your P2Pool peers.
    NodeP2p,
    Peers,
}

/// What an ASIC can mine: BCH (merge-mined tokens as they appear), or an
/// ASIC-exclusive token instead (once one is registered).
/// What a pool's miners mine: ASIC pools now, GPU pools later.
/// Named by hardware; each choice's line names its modes.
const POOL_TARGETS: [&str; 2] = ["ASIC", "GPU rigs"];

const ASIC_TARGETS: [&str; 2] = [
    "BCH + merge-mined CashTokens",
    "ASIC-exclusive CashTokens (SAFA, ...)",
];

struct SetupFlow {
    step: SetupStep,
    profiles: MiningProfiles,
    profile_path: Option<PathBuf>,
    profile_selected: usize,
    active_profile: Option<usize>,
    profile_name_input: String,
    profile_delete_pending: bool,
    /// Every profile's kept choices, for the profile list.
    saved_choices: std::collections::BTreeMap<String, ProfileChoices>,
    sources: SharedSources,
    sources_path: Option<PathBuf>,
    base_config: RuntimeConfig,
    overrides: SetupOverrides,
    mode: MiningMode,
    asic_target: usize,
    /// Where an ASIC mines, the pool it joins or runs.
    asic_mining: AsicMining,
    /// Whether GPUs mine alone or join a GPU pool or farm.
    gpu_join: bool,
    pool_kind: PoolKind,
    /// A pool to run is for ASICs (0) or GPUs (1).
    pool_target: usize,
    /// What an ASIC pool runs. P2Pool's own donation and
    /// the node's P2P address are `config.p2pool`'s.
    pool_mode: PoolMode,
    /// Your P2Pool peers (P2Pool's `settings.json`, as
    /// `pickaxe p2pool set --peer` keeps them), saved by Start.
    p2pool_peers: Vec<String>,
    join_address: String,
    join_key: String,
    pool_fee: crate::donation::bch::BchDonation,
    pool_fee_mode: crate::donation::bch::FeeMode,
    /// Empty: the payout address.
    pool_fee_address: String,
    pool_tag: String,
    /// The Advanced section and its values.
    advanced_open: bool,
    // What: the Pickaxe donation rows in Advanced show their rate only once
    // opened (Enter or a click); closing Advanced closes them again.
    // Why: the owner's rule (2026-12-12): the donation is documented and
    // one step away for anyone who wants it, but not shown on every setup.
    // Look here if: a donation row shows its rate unopened, or < > change
    // a rate the miner has not seen.
    donation_shown: bool,
    /// `None` is the server's default start difficulty (4096).
    start_difficulty: Option<u64>,
    sv1_port: u16,
    sv2_port: u16,
    /// A pool join's SV2 door: open or closed.
    sv2_door: bool,
    /// The port templates are served on; `None` serves none.
    template_port: Option<u16>,
    /// Backup pools, each a one-line SV2 address with its key.
    backups: Vec<String>,
    /// Empty: the payout address.
    pool_user: String,
    /// Join a pool's Job Declaration; `None` is off.
    job_declaration: Option<crate::config::SavedDeclaration>,
    p2pool_prepare_api: String,
    /// Empty: no second node checks the pool's payouts.
    jd_verify_node: String,
    /// Empty: the joined P2Pool node's API is looked for on its host.
    p2pool_api: String,
    /// With P2Pool as the pool type, run your own P2Pool node
    /// with your node (true) or join someone's P2Pool node (false).
    own_p2pool: bool,
    /// The Job Declaration modes an ASIC pool accepts; `None` is off.
    accept_jd: Option<crate::config::SavedAccept>,
    /// Solo mining's fallback pools, each a one-line SV2 address with its
    /// key.
    fallback_pools: Vec<String>,
    /// The ASIC-exclusive token chosen, by position in the
    /// network's list.
    asic_token: usize,
    /// The network's ASIC-exclusive tokens; tests replace the list.
    asic_tokens: fn(MiningNetwork) -> Vec<AsicToken>,
    /// The GPU farm's or pool's rigs' port (`None`: no farm,
    /// or 3340 for a pool), rigs only, and a rig's name (empty: the
    /// computer's).
    rig_port: Option<u16>,
    rigs_only: bool,
    rig_name: String,
    /// The node's ZMQ block notices: empty for bitcoin.conf's,
    /// `off`, or tcp://HOST:PORT.
    node_zmq: String,
    token_input: String,
    token_selected: usize,
    /// The GPU token is ELECTRIC, mined by its own session, and
    /// its fee pot for the payout address entered (made once per address).
    electric: bool,
    electric_pot: Option<(String, Result<ElectricPot, String>)>,
    /// A hash split between every GPU token, and its shares.
    split: bool,
    split_shares: Option<crate::hash_split::Shares>,
    /// A share changes only after Enter opens it for editing, so a stray
    /// arrow key cannot move a split the operator settled on.
    share_editing: bool,
    /// The ELECTRIC fee pot shown full-screen (F on the settings page), so
    /// its QR code can be scanned whatever the terminal's size.
    pot_view: bool,
    /// The fee pot's balance as Start read it (sats, claims
    /// it pays), and the pot whose shortfall Start already warned about, so
    /// the next press starts anyway. Tests swap the reader.
    pot_balance: Option<Result<(u64, u64), String>>,
    pot_warned: Option<String>,
    pot_reader: PotReader,
    /// Used instead of `pot_reader` while a previous funded pot
    /// may be mined, with the address of the pot it read.
    pot_chooser: PotChooser,
    pot_address: Option<mpsc::Receiver<Option<String>>>,
    /// The balance read in the background while the pot
    /// shows, for the pot it was read for, and when the last one finished.
    pot_read: Option<(String, mpsc::Receiver<PotBalance>)>,
    pot_read_at: Option<Instant>,
    settings_row: usize,
    editing: Option<TextField>,
    text_input: String,
    connection_kind: ConnectionKind,
    connection_selected: usize,
    devices: Vec<GpuDevice>,
    /// How `devices` was listed. With `Auto` it holds each physical GPU once
    /// and a saved choice names GPUs by position, as `--device` does; with a
    /// backend it is that backend's list and a choice names its ordinals.
    prefer: BackendKind,
    /// Which of `devices` mine.
    chosen: Vec<bool>,
    /// The GPU under the cursor on the GPU list.
    selected: usize,
    config: RuntimeConfig,
    status_line: String,
    /// The check for a BCH node on this computer, started when the BCH node
    /// list opens.
    local_node: LocalNodeCheck,
    /// How the check looks; tests replace it.
    probe_local_node: fn(MiningNetwork) -> crate::node::LocalNode,
    /// The network and start of the last look at
    /// this computer (its node and its usual ports), and the node and
    /// Fulcrum server from here that `apply_connections` last put on the
    /// config.
    looked_here: Option<(MiningNetwork, Instant)>,
    applied_here: (Option<String>, Option<String>),
    /// Each saved node's check by URL, where running checks
    /// report, and how a node is checked (tests replace it).
    node_checks: std::collections::HashMap<String, crate::node::NodeCheck>,
    node_checks_rx: Option<(
        MiningNetwork,
        mpsc::Receiver<(String, crate::node::NodeCheck)>,
    )>,
    check_node: fn(&str, MiningNetwork) -> crate::node::NodeCheck,
    /// What was found on this computer (nodes on other ports,
    /// Fulcrum servers, ZMQ), and how it is looked for (tests replace it).
    found: Option<(MiningNetwork, Vec<crate::node_find::Found>)>,
    finder: Option<(MiningNetwork, mpsc::Receiver<Vec<crate::node_find::Found>>)>,
    find_here: fn(MiningNetwork) -> Vec<crate::node_find::Found>,
    /// Another computer's search: what was found there (with
    /// the computer as shown), the search under way, a public address
    /// awaiting [Y] (as shown, and its host), and how a computer is
    /// searched (tests replace it).
    found_there: Option<(MiningNetwork, String, Vec<crate::node_find::Found>)>,
    finder_there: Option<ThereSearch>,
    public_question: Option<(String, String)>,
    find_there: fn(&str, MiningNetwork, bool) -> Search,
    /// The Tailscale network's computers, the list while it
    /// is asked for, the one under the cursor, and how it is asked for
    /// (tests replace it).
    tailscale: Option<PeerList>,
    tailscale_rx: Option<mpsc::Receiver<PeerList>>,
    tailscale_selected: usize,
    list_tailscale: fn() -> PeerList,
    /// The cookie files saved for nodes (or why they cannot be
    /// read), where they are kept, and how node logins get them (tests
    /// replace it).
    cookies: Result<crate::config::NodeCookies, String>,
    cookies_path: Option<PathBuf>,
    apply_cookies: fn(Vec<(String, u16, PathBuf)>),
}

/// What a search of another computer gives, and the Tailscale
/// network's computers.
type Search = Result<Vec<crate::node_find::Found>, crate::node_find::NotSearched>;
type PeerList = Result<Vec<crate::node_find::TailscalePeer>, String>;

/// A search of another computer under way.
struct ThereSearch {
    network: MiningNetwork,
    /// The computer as shown, and as searched.
    label: String,
    host: String,
    receive: mpsc::Receiver<Search>,
}

/// Whether two connection URLs name the same endpoint, logins
/// aside.
fn same_endpoint(a: &str, b: &str) -> bool {
    fn bare(url: &str) -> String {
        let url = url.trim().trim_end_matches('/').to_ascii_lowercase();
        match url.split_once("://") {
            Some((scheme, rest)) => {
                let host = rest.rsplit_once('@').map_or(rest, |(_, host)| host);
                format!("{scheme}://{host}")
            }
            None => url,
        }
    }
    bare(a) == bare(b)
}

/// The check for a BCH node on this computer runs in the background, so the
/// BCH node list never waits on it (a refused connection takes about two
/// seconds on Windows).
/// With a synced node's full check (its chain by
/// the fork block, its login, gettxout).
enum LocalNodeCheck {
    Idle,
    Running(MiningNetwork, mpsc::Receiver<LocalLook>),
    Done(
        MiningNetwork,
        crate::node::LocalNode,
        Option<crate::node::NodeCheck>,
    ),
}

/// What the check of this computer's node sends back.
type LocalLook = (crate::node::LocalNode, Option<crate::node::NodeCheck>);

// What: when the setup opens, a profile opens or a new one starts, or the
// network changes, this computer is looked at for the network: BCHN on its
// default port (checked in full once synced) and the usual ports of
// `node_find` (a node on another port such as Knuth's, a Fulcrum server).
// With no node saved for the network and none named on the command line,
// the first node there that is synced, proven on the network and logged in
// to (its cookie) is put on the session's config: GPU tokens take their
// jobs from it, falling back to the Fulcrum servers, when it answers
// gettxout; ASICs and pools take their templates from it, Knuth included. A
// Fulcrum server there that is proven on the network is tried after the
// saved servers and before the built-in ones, unless --fulcrum names them.
// Nothing is saved: the lists, the profiles and other profiles stay as they
// are, and saving the node from the list keeps it. A syncing node is not
// used and the row shows its progress; the first session started after it
// is synced uses it (a running session never switches). Start waits a
// moment for a look still under way.
// Why: a node or Fulcrum server on the same computer was used only once
// added by hand; the public servers stay the fallback.
// Look here if: a node or Fulcrum server on this computer is used, or not
// used, unexpectedly.
/// How long Start waits for a look at this computer still under way.
const LOCAL_LOOK_WAIT: Duration = Duration::from_secs(5);
/// A look at this computer this recent is used again when a profile opens.
const LOCAL_LOOK_FRESH: Duration = Duration::from_secs(60);

/// What a profile needs a node for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NodeUse {
    /// GPU token jobs: the token's state, which needs gettxout.
    TokenJobs,
    /// BCH block templates for ASICs and pools.
    Templates,
}

/// A node on this computer that answered on the selected network.
#[derive(Debug, Clone, Copy)]
struct NodeHere<'a> {
    url: &'a str,
    info: &'a crate::node::NodeInfo,
    /// Synced, proven on the network and logged in to, with whether it
    /// answers gettxout; `None` otherwise (syncing, or its check failed).
    ready: Option<bool>,
}

/// Takes a result from `receive`, waiting at most `wait`.
fn receive_within<T>(receive: &mpsc::Receiver<T>, wait: Duration) -> Result<T, mpsc::TryRecvError> {
    if wait.is_zero() {
        return receive.try_recv();
    }
    receive.recv_timeout(wait).map_err(|error| match error {
        mpsc::RecvTimeoutError::Timeout => mpsc::TryRecvError::Empty,
        mpsc::RecvTimeoutError::Disconnected => mpsc::TryRecvError::Disconnected,
    })
}

/// The GPUs that mine unless chosen otherwise: every discrete GPU, or every
/// GPU when none is discrete.
fn default_choice(devices: &[GpuDevice]) -> Vec<bool> {
    let any_discrete = devices.iter().any(|device| !device.integrated);
    devices
        .iter()
        .map(|device| !device.integrated || !any_discrete)
        .collect()
}

impl SetupFlow {
    /// Creates a SetupFlow for the terminal interface; `default_gpus` start
    /// ticked.
    fn new(
        config: RuntimeConfig,
        devices: Vec<GpuDevice>,
        prefer: BackendKind,
        default_gpus: &[GpuDevice],
    ) -> Result<Self, String> {
        if devices.is_empty() {
            return Err("no validated production GPU device found".into());
        }
        let ticked: Vec<bool> = devices
            .iter()
            .map(|device| {
                default_gpus
                    .iter()
                    .any(|gpu| gpu.backend == device.backend && gpu.index == device.index)
            })
            .collect();
        let chosen = if ticked.contains(&true) {
            ticked
        } else {
            default_choice(&devices)
        };
        let selected = chosen.iter().position(|chosen| *chosen).unwrap_or(0);
        Ok(Self {
            step: SetupStep::Hardware,
            profiles: MiningProfiles::default(),
            profile_path: None,
            profile_selected: 0,
            active_profile: None,
            profile_name_input: String::new(),
            profile_delete_pending: false,
            saved_choices: Default::default(),
            sources: SharedSources::default(),
            sources_path: None,
            base_config: config.clone(),
            overrides: SetupOverrides::default(),
            mode: MiningMode::Gpu,
            asic_target: 0,
            asic_mining: AsicMining::Solo,
            gpu_join: false,
            pool_kind: PoolKind::Normal,
            pool_target: 0,
            pool_mode: PoolMode::PublicSolo,
            p2pool_peers: Vec::new(),
            join_address: String::new(),
            join_key: String::new(),
            pool_fee: SetupFlow::server_defaults().0,
            pool_fee_mode: SetupFlow::server_defaults().1,
            pool_fee_address: String::new(),
            pool_tag: String::new(),
            advanced_open: false,
            donation_shown: false,
            start_difficulty: None,
            sv1_port: DEFAULT_SV1_PORT,
            sv2_port: DEFAULT_SV2_PORT,
            sv2_door: false,
            template_port: None,
            backups: Vec::new(),
            pool_user: String::new(),
            job_declaration: None,
            p2pool_prepare_api: String::new(),
            jd_verify_node: String::new(),
            p2pool_api: String::new(),
            own_p2pool: false,
            accept_jd: None,
            fallback_pools: Vec::new(),
            asic_token: 0,
            asic_tokens: registered_asic_tokens,
            rig_port: None,
            rigs_only: false,
            rig_name: String::new(),
            node_zmq: String::new(),
            token_input: String::new(),
            token_selected: 0,
            electric: false,
            electric_pot: None,
            split: false,
            split_shares: None,
            share_editing: false,
            pot_view: false,
            pot_balance: None,
            pot_warned: None,
            pot_reader: crate::electric::miner::pot_balance,
            pot_chooser: crate::electric::miner::pot_reading,
            pot_address: None,
            pot_read: None,
            pot_read_at: None,
            settings_row: 0,
            editing: None,
            text_input: String::new(),
            connection_kind: ConnectionKind::Fulcrum,
            connection_selected: 0,
            devices,
            prefer,
            chosen,
            selected,
            config,
            status_line: String::new(),
            local_node: LocalNodeCheck::Idle,
            #[cfg(not(test))]
            probe_local_node: crate::node::probe_local_node,
            #[cfg(test)]
            probe_local_node: |_| crate::node::LocalNode::Missing,
            looked_here: None,
            applied_here: (None, None),
            node_checks: std::collections::HashMap::new(),
            node_checks_rx: None,
            #[cfg(not(test))]
            check_node: crate::node::check_node,
            #[cfg(test)]
            check_node: |_, _| crate::node::NodeCheck::NoAnswer("not checked in tests".into()),
            found: None,
            finder: None,
            #[cfg(not(test))]
            find_here: crate::node_find::find_on_this_computer,
            #[cfg(test)]
            find_here: |_| Vec::new(),
            found_there: None,
            finder_there: None,
            public_question: None,
            #[cfg(not(test))]
            find_there: crate::node_find::find_on_host,
            #[cfg(test)]
            find_there: |_, _, _| Ok(Vec::new()),
            tailscale: None,
            tailscale_rx: None,
            tailscale_selected: 0,
            #[cfg(not(test))]
            list_tailscale: crate::node_find::tailscale_peers,
            #[cfg(test)]
            list_tailscale: || Err("Tailscale is not asked in tests".into()),
            cookies: Ok(crate::config::NodeCookies::default()),
            cookies_path: None,
            #[cfg(not(test))]
            apply_cookies: crate::node::set_cookie_files,
            #[cfg(test)]
            apply_cookies: |_| {},
        })
    }

    /// Starts looking for a BCH node on this computer.
    fn check_local_node(&mut self) {
        self.probe_here();
        // And every saved node of the network, and the rest of
        // this computer.
        self.check_saved_nodes();
        self.find_here_start();
    }

    /// Asks BCHN's default address on this computer, on its own thread.
    fn probe_here(&mut self) {
        let (send, receive) = mpsc::channel();
        let network = self.config.network;
        let (probe, check) = (self.probe_local_node, self.check_node);
        thread::spawn(move || {
            let found = probe(network);
            // A synced node of the network is
            // checked in full before the setup uses it unasked.
            let check = match &found {
                crate::node::LocalNode::Found(info)
                    if info.network() == Some(network) && info.synced() =>
                {
                    Some(check(crate::node::local_node_url(network), network))
                }
                _ => None,
            };
            let _ = send.send((found, check));
        });
        self.local_node = LocalNodeCheck::Running(network, receive);
    }

    /// Looks at this computer for the selected
    /// network (its node, and what answers at the usual ports), unless such
    /// a look started within `LOCAL_LOOK_FRESH`.
    fn look_here(&mut self) {
        let network = self.config.network;
        let node_looked = matches!(&self.local_node,
            LocalNodeCheck::Running(at, _) | LocalNodeCheck::Done(at, ..) if *at == network);
        let ports_looked = self.finder.as_ref().is_some_and(|(at, _)| *at == network)
            || self.found.as_ref().is_some_and(|(at, _)| *at == network);
        if node_looked
            && ports_looked
            && self
                .looked_here
                .is_some_and(|(at, started)| at == network && started.elapsed() < LOCAL_LOOK_FRESH)
        {
            return;
        }
        self.looked_here = Some((network, Instant::now()));
        if !self.finder.as_ref().is_some_and(|(at, _)| *at == network) {
            self.found = None;
        }
        self.probe_here();
        self.find_here_start();
    }

    /// Whether `code` presses Start on the settings page.
    fn presses_start(&self, code: KeyCode) -> bool {
        code == KeyCode::Enter
            && self.step == SetupStep::Settings
            && self.editing.is_none()
            && !self.pot_view
            && !self.share_editing
            && self.current_row() == SettingsRow::Start
    }

    /// Whether a look at this computer for the selected network is under
    /// way.
    fn looking_here(&self) -> bool {
        let network = self.config.network;
        matches!(&self.local_node, LocalNodeCheck::Running(at, _) if *at == network)
            || self.finder.as_ref().is_some_and(|(at, _)| *at == network)
    }

    /// Looks for nodes on other ports, Fulcrum servers and ZMQ
    /// on this computer, on its own thread.
    fn find_here_start(&mut self) {
        let network = self.config.network;
        // A search for the other network is
        // dropped, since the network changed.
        if self.finder.as_ref().is_some_and(|(at, _)| *at == network)
            || self.found.as_ref().is_some_and(|(at, _)| *at == network)
        {
            return;
        }
        let (send, receive) = mpsc::channel();
        let find = self.find_here;
        thread::spawn(move || {
            let _ = send.send(find(network));
        });
        self.finder = Some((network, receive));
    }

    /// Takes what the search found, once it is done, waiting at most `wait`
    /// for a search of the selected network.
    fn poll_finder(&mut self, wait: Duration) {
        let Some((network, receive)) = &self.finder else {
            return;
        };
        let network = *network;
        let wait = if network == self.config.network {
            wait
        } else {
            Duration::ZERO
        };
        match receive_within(receive, wait) {
            Ok(found) => {
                self.found = Some((network, found));
                self.finder = None;
            }
            Err(mpsc::TryRecvError::Empty) => {}
            Err(mpsc::TryRecvError::Disconnected) => self.finder = None,
        }
    }

    /// What the search found on the selected network, besides the BCH node
    /// on its default port (which the list offers apart).
    fn found_here(&self) -> Vec<&crate::node_find::Found> {
        let network = self.config.network;
        match &self.found {
            Some((at, found)) if *at == network => found
                .iter()
                .filter(|found| {
                    !matches!(found, crate::node_find::Found::Node { url, .. }
                        if crate::node::is_local_node_url(url, network))
                })
                .collect(),
            _ => Vec::new(),
        }
    }

    // Another computer
    // What: F names a computer (a name, `.local` name or address) and T
    // picks one of the Tailscale network's; its usual ports are searched on
    // a thread, as on this PC, and a public address only after [Y]. What
    // answered is listed, and Enter adds a node or Fulcrum server found.
    // Why: a node on another computer was typed in full, port included.
    // Look here if: a search of another computer never ends, or lists
    // nothing although its node answers.
    fn find_there_start(&mut self, label: String, host: String, public_ok: bool) {
        let network = self.config.network;
        let (send, receive) = mpsc::channel();
        let find = self.find_there;
        let searched = host.clone();
        thread::spawn(move || {
            let _ = send.send(find(&searched, network, public_ok));
        });
        self.public_question = None;
        self.finder_there = Some(ThereSearch {
            network,
            label,
            host,
            receive,
        });
    }

    /// Takes what the search of another computer found, once it is done;
    /// a public address asks for [Y].
    fn poll_finder_there(&mut self) {
        let Some(search) = &self.finder_there else {
            return;
        };
        let result = match search.receive.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(crate::node_find::NotSearched::Bad(
                "the search stopped".into(),
            )),
        };
        let Some(search) = self.finder_there.take() else {
            return;
        };
        match result {
            Ok(found) => {
                self.found_there = Some((search.network, search.label.clone(), found));
                // The cursor moves to the first thing found there that the
                // list can add, if it rests on "+ add".
                let count = self
                    .sources
                    .list(self.config.network, self.connection_kind)
                    .len();
                let before = count + 1 + usize::from(self.local_node_offer().is_some());
                let position = self
                    .found_offers()
                    .iter()
                    .position(|(place, _)| *place == search.label);
                if let Some(position) = position {
                    if self.step == SetupStep::Connections
                        && self.editing.is_none()
                        && self.connection_selected == count
                    {
                        self.connection_selected = before + position;
                    }
                }
            }
            Err(crate::node_find::NotSearched::NeedsYes(question)) => {
                self.status_line = format!("{question} [Y] yes");
                self.public_question = Some((search.label, search.host));
            }
            Err(crate::node_find::NotSearched::Bad(error)) => self.status_line = error,
        }
    }

    /// Everything found on this PC (besides BCHN on its default port) and
    /// on another computer, with where.
    fn found_everywhere(&self) -> Vec<(String, &crate::node_find::Found)> {
        let network = self.config.network;
        let mut found: Vec<(String, &crate::node_find::Found)> = self
            .found_here()
            .into_iter()
            .map(|found| ("this PC".to_owned(), found))
            .collect();
        if let Some((at, label, there)) = &self.found_there {
            if *at == network {
                found.extend(there.iter().map(|item| (label.clone(), item)));
            }
        }
        found
    }

    /// What the searches found that this list can add with Enter, with
    /// where: on the BCH node list a node that answered or wants its login,
    /// on the Fulcrum list a Fulcrum server that answered; none saved yet.
    fn found_offers(&self) -> Vec<(String, &crate::node_find::Found)> {
        use crate::node_find::Found;
        let saved = self.sources.list(self.config.network, self.connection_kind);
        self.found_everywhere()
            .into_iter()
            .filter(|(_, found)| match (self.connection_kind, found) {
                (ConnectionKind::Node, Found::Node { check, .. }) => matches!(
                    check,
                    crate::node::NodeCheck::Ready { .. } | crate::node::NodeCheck::NeedsLogin
                ),
                (ConnectionKind::Fulcrum, Found::Fulcrum { report, .. }) => report.is_ok(),
                _ => false,
            })
            .filter(|(_, found)| !saved.iter().any(|url| same_endpoint(url, found.url())))
            .collect()
    }

    /// Saves a node or Fulcrum server found, for every profile on the
    /// network.
    fn add_found(&mut self, url: String) {
        let network = self.config.network;
        let count = self.sources.list(network, self.connection_kind).len();
        let mut updated = self.sources.clone();
        match updated.put(network, self.connection_kind, None, &url) {
            Ok(()) => {
                self.sources = updated;
                self.status_line = match self.save_sources() {
                    Ok(()) => format!(
                        "Added {} for every profile on {}.",
                        crate::node::redact_url(&url),
                        network_label(network)
                    ),
                    Err(error) => error,
                };
                self.connection_selected = count;
                if self.connection_kind == ConnectionKind::Node {
                    self.check_saved_nodes();
                }
            }
            Err(error) => self.status_line = error,
        }
    }

    // The Tailscale network's computers
    // What: T lists the computers of the Tailscale network that are online
    // (asked of `tailscale status --json` on a thread), and Enter searches
    // the one chosen, as F does.
    // Why: a node on another computer of the tailnet is easier to pick than
    // to type.
    // Look here if: the list stays empty while Tailscale shows computers.
    fn open_tailscale(&mut self) {
        self.step = SetupStep::TailscalePeers;
        self.tailscale_selected = 0;
        if self.tailscale_rx.is_none() {
            let (send, receive) = mpsc::channel();
            let list = self.list_tailscale;
            thread::spawn(move || {
                let _ = send.send(list());
            });
            self.tailscale = None;
            self.tailscale_rx = Some(receive);
        }
    }

    fn poll_tailscale(&mut self) {
        let Some(receive) = &self.tailscale_rx else {
            return;
        };
        let result = match receive.try_recv() {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err("Tailscale did not answer".into()),
        };
        self.tailscale = Some(result);
        self.tailscale_rx = None;
    }

    /// The Tailscale list: Enter searches the computer chosen.
    fn handle_tailscale_key(&mut self, key: KeyEvent) -> SetupAction {
        self.status_line.clear();
        let peers = match &self.tailscale {
            Some(Ok(peers)) => peers.clone(),
            _ => Vec::new(),
        };
        let count = peers.len().max(1);
        match key.code {
            KeyCode::Esc => self.step = SetupStep::Connections,
            KeyCode::Up => self.tailscale_selected = (self.tailscale_selected + count - 1) % count,
            KeyCode::Down => self.tailscale_selected = (self.tailscale_selected + 1) % count,
            KeyCode::Enter => {
                if let Some(peer) = peers.get(self.tailscale_selected) {
                    let label = if peer.name == peer.address {
                        peer.address.clone()
                    } else {
                        format!("{} ({})", peer.name, peer.address)
                    };
                    self.find_there_start(label, peer.address.clone(), false);
                    self.step = SetupStep::Connections;
                }
            }
            _ => {}
        }
        SetupAction::Continue
    }

    // Saved cookie files
    // What: C on a saved node gives the cookie file Pickaxe logs in to it
    // with (Knuth's, a custom data folder's, a shared folder's); an empty
    // field removes it. The list is kept owner-only beside the
    // configuration and used at once.
    // Why: such a node wanted its password typed into its URL.
    // Look here if: a node still wants its login after its cookie file
    // was given.
    fn selected_node_endpoint(&self) -> Option<(String, u16)> {
        let url = self
            .sources
            .list(self.config.network, ConnectionKind::Node)
            .get(self.connection_selected)?
            .clone();
        crate::node::node_host_port(&url).ok()
    }

    /// Checks each saved node of the network on its own thread
    /// (at most 16); the list shows "checking…" until each reports.
    fn check_saved_nodes(&mut self) {
        let network = self.config.network;
        let urls: Vec<String> = self
            .sources
            .list(network, ConnectionKind::Node)
            .iter()
            .take(16)
            .cloned()
            .collect();
        self.node_checks.clear();
        let (send, receive) = mpsc::channel();
        let check = self.check_node;
        for url in urls {
            let send = send.clone();
            thread::spawn(move || {
                let result = check(&url, network);
                let _ = send.send((url, result));
            });
        }
        self.node_checks_rx = Some((network, receive));
    }

    /// Takes the checks that have reported.
    fn poll_node_checks(&mut self) {
        let Some((network, receive)) = &self.node_checks_rx else {
            return;
        };
        if *network != self.config.network {
            self.node_checks_rx = None;
            return;
        }
        while let Ok((url, check)) = receive.try_recv() {
            self.node_checks.insert(url, check);
        }
    }

    fn checking_local_node(&self) -> bool {
        matches!(self.local_node, LocalNodeCheck::Running(..))
    }

    /// Takes the check's result once it is in. The cursor moves to the
    /// offered node if it still rests on "+ add node", so Enter adds it.
    fn poll_local_node(&mut self) {
        // The saved nodes' checks and the search too.
        self.poll_node_checks();
        self.poll_finder_there();
        self.poll_tailscale();
        if let Err(error) = self.take_looks_here(Duration::ZERO) {
            self.status_line = error;
        }
    }

    /// Takes the check of this computer's node
    /// and the search of this computer once they are in, waiting at most
    /// `wait` for them; when what the session would use from here (for the
    /// profile as it is now) is not what the config has, the connections
    /// go on the config again.
    fn take_looks_here(&mut self, wait: Duration) -> Result<(), String> {
        let deadline = Instant::now() + wait;
        self.take_local_node(wait);
        self.poll_finder(deadline.saturating_duration_since(Instant::now()));
        if self.sources_here() == self.applied_here {
            return Ok(());
        }
        self.apply_connections()
    }

    /// Takes the check of this computer's node, waiting at most `wait` for
    /// a check of the selected network.
    fn take_local_node(&mut self, wait: Duration) {
        let LocalNodeCheck::Running(network, receive) = &self.local_node else {
            return;
        };
        let network = *network;
        let wait = if network == self.config.network {
            wait
        } else {
            Duration::ZERO
        };
        let (result, check) = match receive_within(receive, wait) {
            Ok(result) => result,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => (crate::node::LocalNode::Missing, None),
        };
        self.local_node = LocalNodeCheck::Done(network, result, check);
        let count = self
            .sources
            .list(self.config.network, ConnectionKind::Node)
            .len();
        if self.step == SetupStep::Connections
            && self.editing.is_none()
            && self.connection_selected == count
            && self.local_node_offer().is_some()
        {
            self.connection_selected = count + 1;
        }
    }

    /// The node on this computer when it can be added: found on the
    /// selected network and not saved yet.
    fn local_node_offer(&self) -> Option<&crate::node::NodeInfo> {
        let network = self.config.network;
        match &self.local_node {
            LocalNodeCheck::Done(checked, crate::node::LocalNode::Found(info), _)
                if *checked == network
                    && self.connection_kind == ConnectionKind::Node
                    && info.network() == Some(network)
                    && !self
                        .sources
                        .list(network, ConnectionKind::Node)
                        .iter()
                        .any(|url| crate::node::is_local_node_url(url, network)) =>
            {
                Some(info)
            }
            _ => None,
        }
    }

    /// What the profile needs a node for, if
    /// anything: GPU tokens their jobs, ASICs and pools their templates. A
    /// GPU joining a pool or farm, an ASIC-exclusive token and an ASIC
    /// joining a pool with its jobs need none.
    fn node_use(&self) -> Option<NodeUse> {
        match self.mode {
            MiningMode::Gpu if self.gpu_join => None,
            MiningMode::Gpu => Some(NodeUse::TokenJobs),
            MiningMode::Pool if self.pool_target != 0 => Some(NodeUse::TokenJobs),
            MiningMode::Pool => Some(NodeUse::Templates),
            MiningMode::Asic if self.asic_target != 0 => None,
            MiningMode::Asic
                if self.asic_mining == AsicMining::JoinPool
                    && self.job_declaration.is_none()
                    && !(self.pool_kind == PoolKind::P2PoolV2 && self.own_p2pool) =>
            {
                None
            }
            MiningMode::Asic => Some(NodeUse::Templates),
        }
    }

    /// Whether the miner chose the network's node: saved for the network,
    /// or named on the command line; for token jobs `--source fulcrum` too.
    fn node_chosen(&self, node_use: NodeUse) -> bool {
        self.overrides.node_rpc.is_some()
            || !self
                .sources
                .list(self.config.network, ConnectionKind::Node)
                .is_empty()
            || (node_use == NodeUse::TokenJobs
                && self.overrides.source.as_deref().is_some_and(|source| {
                    matches!(
                        crate::config::JobSource::parse(source),
                        Ok(crate::config::JobSource::Fulcrum)
                    )
                }))
    }

    /// The nodes on this computer that answered on the selected network:
    /// BCHN on its default port first, then those on the other usual ports.
    fn nodes_here(&self) -> Vec<NodeHere<'_>> {
        use crate::node::{LocalNode, NodeCheck};
        let network = self.config.network;
        let mut nodes = Vec::new();
        if let LocalNodeCheck::Done(checked, LocalNode::Found(info), check) = &self.local_node {
            if *checked == network && info.network() == Some(network) {
                nodes.push(NodeHere {
                    url: crate::node::local_node_url(network),
                    info,
                    ready: match check {
                        Some(NodeCheck::Ready {
                            info: checked,
                            follows_photon,
                        }) if info.synced() && checked.synced() => Some(*follows_photon),
                        _ => None,
                    },
                });
            }
        }
        for found in self.found_here() {
            if let crate::node_find::Found::Node {
                url,
                check:
                    NodeCheck::Ready {
                        info,
                        follows_photon,
                    },
                ..
            } = found
            {
                // Read over gRPC or Cap'n Proto alone: it cannot mine.
                if !crate::node::takes_templates(url) {
                    continue;
                }
                nodes.push(NodeHere {
                    url,
                    info,
                    ready: info.synced().then_some(*follows_photon),
                });
            }
        }
        nodes
    }

    /// The node on this computer the session uses unasked: none chosen for
    /// the network, and the first node here that is ready for what the
    /// profile needs it for (gettxout for token jobs).
    fn node_used_here(&self) -> Option<NodeHere<'_>> {
        let node_use = self.node_use()?;
        if self.node_chosen(node_use) {
            return None;
        }
        self.nodes_here()
            .into_iter()
            .find(|node| match (node.ready, node_use) {
                (Some(follows_photon), NodeUse::TokenJobs) => follows_photon,
                (Some(_), NodeUse::Templates) => true,
                (None, _) => false,
            })
    }

    /// The Fulcrum server on this computer the session tries after the
    /// saved ones and before the built-in ones: the first one found that is
    /// on the network and not saved, unless --fulcrum names the servers.
    fn fulcrum_used_here(&self) -> Option<&str> {
        if self.overrides.fulcrum.is_some() {
            return None;
        }
        let saved = self
            .sources
            .list(self.config.network, ConnectionKind::Fulcrum);
        self.found_here().into_iter().find_map(|found| match found {
            crate::node_find::Found::Fulcrum { url, report: Ok(_) }
                if !saved.iter().any(|entry| same_endpoint(entry, url)) =>
            {
                Some(url.as_str())
            }
            _ => None,
        })
    }

    /// What the session uses unasked from this computer: its node and its
    /// Fulcrum server.
    fn sources_here(&self) -> (Option<String>, Option<String>) {
        (
            self.node_used_here().map(|node| node.url.to_owned()),
            self.fulcrum_used_here().map(str::to_owned),
        )
    }

    /// The GPU token as the Token row names it.
    fn token_label(&self) -> String {
        if self.split {
            "the hash split".into()
        } else if self.electric {
            "ELECTRIC".into()
        } else {
            self.config.token.as_str().to_owned()
        }
    }

    /// The BCH node row: the saved nodes, or else this computer's node when
    /// the session uses it, cannot, or not yet.
    fn node_row(&self) -> String {
        let network = self.config.network;
        let label = network_label(network);
        let gpu = self.mode == MiningMode::Gpu;
        if self.overrides.node_rpc.is_some() {
            return if gpu {
                "named on the command line; jobs come from it first".into()
            } else {
                "named on the command line".into()
            };
        }
        if let Some(here) = self.node_here_row() {
            return here;
        }
        // GPU mining takes its token jobs from a saved node
        // first, and from the Fulcrum servers without one.
        match (self.sources.list(network, ConnectionKind::Node).len(), gpu) {
            (0, true) => format!("none saved for {label}; jobs come from the Fulcrum servers"),
            (0, false) => format!("none saved for {label}"),
            (nodes, true) => format!("{nodes} saved for {label}; jobs come from your node first"),
            (nodes, false) => format!("{nodes} saved for {label}"),
        }
    }

    /// The node row for this computer's node while none is chosen: used,
    /// unable to follow the token, syncing, wanting its login, or still
    /// looked for; `None` otherwise.
    fn node_here_row(&self) -> Option<String> {
        let node_use = self.node_use()?;
        if self.node_chosen(node_use) {
            return None;
        }
        let label = network_label(self.config.network);
        if let Some(node) = self.node_used_here() {
            let name = node.info.client_name();
            return Some(match node_use {
                NodeUse::TokenJobs => format!(
                    "this computer's {name} (synced): used first; Fulcrum servers as fallback"
                ),
                NodeUse::Templates => {
                    format!("this computer's {name} (synced): its templates are used")
                }
            });
        }
        let nodes = self.nodes_here();
        // A synced node without gettxout cannot follow the token.
        if let Some(node) = nodes.iter().find(|node| node.ready == Some(false)) {
            return Some(format!(
                "this computer's {} (synced) has no gettxout, which {} needs: jobs come from the \
                 Fulcrum servers",
                node.info.client_name(),
                self.token_label()
            ));
        }
        if let Some(node) = nodes.iter().find(|node| !node.info.synced()) {
            let (name, percent) = (node.info.client_name(), node.info.sync_percent());
            return Some(match node_use {
                NodeUse::TokenJobs => format!(
                    "this computer's {name} (syncing {percent}%): jobs come from the Fulcrum \
                     servers until it is synced"
                ),
                NodeUse::Templates => {
                    format!("this computer's {name} (syncing {percent}%): used once it is synced")
                }
            });
        }
        if self.looking_here() {
            return Some(format!("none saved for {label}; looking at this computer…"));
        }
        let network = self.config.network;
        matches!(&self.local_node,
            LocalNodeCheck::Done(at, crate::node::LocalNode::NeedsLogin, _) if *at == network)
        .then(|| format!("none saved for {label}; the node on this computer wants its RPC login"))
    }

    /// The Fulcrum row: the saved servers, this computer's when the session
    /// tries it, then the built-in ones.
    fn fulcrum_row(&self) -> String {
        let network = self.config.network;
        let label = network_label(network);
        let builtin = match network {
            MiningNetwork::Mainnet => crate::protocol::FULCRUM_WSS_BOOTSTRAP.len(),
            MiningNetwork::Chipnet => crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP.len(),
        };
        let yours = self.sources.list(network, ConnectionKind::Fulcrum).len();
        // "Added" are the servers the miner typed in, which may be on
        // another computer; "this computer's Fulcrum" is the local one.
        match (self.fulcrum_used_here(), yours) {
            (None, _) => format!("{builtin} built-in servers · {yours} added ({label})"),
            (Some(_), 0) => {
                format!("this computer's Fulcrum first, then {builtin} built-in servers ({label})")
            }
            (Some(_), _) => format!(
                "{yours} added, then this computer's Fulcrum, then {builtin} built-in servers \
                 ({label})"
            ),
        }
    }

    /// The BCH node list's note on this computer's node while none is
    /// chosen: used unasked, or syncing.
    fn node_here_note(&self) -> Option<String> {
        let node_use = self.node_use()?;
        if self.node_chosen(node_use) {
            return None;
        }
        if let Some(node) = self.node_used_here() {
            return Some(format!(
                "Mining uses the node on this PC ({}) while no node is saved; saving it keeps it.",
                node.url.trim_start_matches("http://")
            ));
        }
        self.nodes_here()
            .iter()
            .find(|node| !node.info.synced())
            .map(|node| {
                format!(
                    "The node on this PC is syncing ({}%): mining uses it from the first start \
                     after it is synced.",
                    node.info.sync_percent()
                )
            })
    }

    /// Saves the node on this computer for every profile on the network.
    fn add_local_node(&mut self) {
        let network = self.config.network;
        let count = self.sources.list(network, ConnectionKind::Node).len();
        let mut updated = self.sources.clone();
        match updated.put(
            network,
            ConnectionKind::Node,
            None,
            crate::node::local_node_url(network),
        ) {
            Ok(()) => {
                self.sources = updated;
                self.status_line = match self.save_sources() {
                    Ok(()) => format!(
                        "Added the BCH node on this PC for every profile on {}.",
                        network_label(network)
                    ),
                    Err(error) => error,
                };
                self.connection_selected = count;
            }
            Err(error) => self.status_line = error,
        }
    }

    /// The GPUs ticked in the setup wizard, in list order.
    fn chosen_gpus(&self) -> Vec<GpuDevice> {
        self.devices
            .iter()
            .zip(&self.chosen)
            .filter(|(_, chosen)| **chosen)
            .map(|(device, _)| device.clone())
            .collect()
    }

    /// Which listed GPUs a saved or command-line choice names; `None` when
    /// it names none of them.
    fn choice_for(&self, backend: BackendKind, selection: &DeviceSelection) -> Option<Vec<bool>> {
        let chosen = match selection {
            DeviceSelection::Default => default_choice(&self.devices),
            DeviceSelection::WithIntegrated => vec![true; self.devices.len()],
            DeviceSelection::Indices(indices) => self
                .devices
                .iter()
                .enumerate()
                .map(|(position, device)| {
                    if backend == BackendKind::Auto {
                        indices.contains(&(position as u32))
                    } else {
                        device.backend == backend && indices.contains(&device.index)
                    }
                })
                .collect(),
        };
        chosen.contains(&true).then_some(chosen)
    }

    /// Ticks exactly `chosen` and puts the cursor on the first ticked GPU.
    fn set_choice(&mut self, chosen: Vec<bool>) {
        self.selected = chosen.iter().position(|chosen| *chosen).unwrap_or(0);
        self.chosen = chosen;
    }

    /// The ticked GPUs as a saved choice. Every discrete GPU, or every GPU,
    /// stays a general choice, so a GPU added later mines too.
    fn saved_choice(&self) -> DeviceSelection {
        if self.chosen == default_choice(&self.devices) {
            DeviceSelection::Default
        } else if self.chosen.iter().all(|chosen| *chosen) {
            DeviceSelection::WithIntegrated
        } else {
            DeviceSelection::Indices(
                self.devices
                    .iter()
                    .enumerate()
                    .filter(|(position, _)| self.chosen[*position])
                    .map(|(position, device)| {
                        if self.prefer == BackendKind::Auto {
                            position as u32
                        } else {
                            device.index
                        }
                    })
                    .collect(),
            )
        }
    }

    /// The GPUs a saved profile mines on, for the profile list.
    fn profile_gpus(&self, settings: &SavedConfig) -> String {
        let backend = settings
            .backend
            .as_deref()
            .and_then(|value| BackendKind::parse(value).ok())
            .unwrap_or(BackendKind::Auto);
        let Some(chosen) = self.choice_for(backend, &settings.device_selection()) else {
            return "GPU".into();
        };
        let names: Vec<&str> = self
            .devices
            .iter()
            .zip(&chosen)
            .filter(|(_, chosen)| **chosen)
            .map(|(device, _)| device.name.as_str())
            .collect();
        match names.as_slice() {
            [name] => (*name).to_string(),
            names => format!("{} GPUs", names.len()),
        }
    }

    fn matching_tokens(&self) -> Vec<crate::config::MiningToken> {
        let query = self.token_input.trim();
        let mut tokens = crate::config::MiningToken::GPU_SUPPORTED
            .iter()
            .copied()
            .filter(|token| {
                query.is_empty()
                    || token
                        .as_str()
                        .to_ascii_lowercase()
                        .contains(&query.to_ascii_lowercase())
                    || crate::config::MiningToken::parse(query, self.config.network).ok()
                        == Some(*token)
            })
            .collect::<Vec<_>>();
        tokens.sort_unstable_by_key(|token| token.as_str());
        tokens
    }

    /// ELECTRIC follows the GPU tokens when the search is empty
    /// or names it (or its category).
    fn electric_listed(&self) -> bool {
        let query = self.token_input.trim().to_ascii_lowercase();
        self.mode == MiningMode::Gpu
            && (query.is_empty()
                || "electric".contains(&query)
                || crate::electric::Deployment::select(self.config.network, None, None, None, None)
                    .is_ok_and(|deployment| deployment.category_hex() == query))
    }

    /// The hash split follows every token when the network has
    /// two or more GPU tokens and the search is empty or names it.
    fn split_listed(&self) -> bool {
        let query = self.token_input.trim().to_ascii_lowercase();
        self.mode == MiningMode::Gpu
            && crate::hash_split::SplitToken::available(self.config.network).len() >= 2
            && (query.is_empty() || "hash split".contains(&query))
    }

    /// The token list's index of the hash split entry.
    fn split_index(&self) -> usize {
        self.matching_tokens().len() + usize::from(self.electric_listed())
    }

    /// The split's shares, every GPU token of the network in
    /// order, evenly at first.
    fn shares(&self) -> crate::hash_split::Shares {
        let tokens = crate::hash_split::SplitToken::available(self.config.network);
        match &self.split_shares {
            Some(shares)
                if shares.len() == tokens.len()
                    && shares.iter().zip(&tokens).all(|((a, _), b)| a == *b) =>
            {
                shares.clone()
            }
            _ => crate::hash_split::Shares::even(&tokens),
        }
    }

    /// ELECTRIC mines, alone or with a share of a split, so its
    /// fee pot is made, shown and checked.
    fn electric_in_use(&self) -> bool {
        self.electric
            || (self.split && self.shares().get(crate::hash_split::SplitToken::Electric) > 0)
    }

    /// Start's check of the fee pot's balance: a pot that can
    /// pay a claim starts at once; otherwise, or if it cannot be read, Start
    /// says so and the next press starts anyway.
    fn start_after_pot_check(&mut self, made_for: String) -> SetupAction {
        if self.pot_warned.as_deref() == Some(made_for.as_str()) {
            return SetupAction::Complete;
        }
        let Some(path) = self.profile_path.clone() else {
            return SetupAction::Complete;
        };
        let balance = (self.pot_reader)(&self.config, &path);
        self.pot_balance = Some(balance.clone());
        match balance {
            Ok((_, claims)) if claims > 0 => return SetupAction::Complete,
            Ok(_) if self.split => {
                self.status_line = "The fee pot cannot pay a claim yet, so the other tokens \
                    mine ELECTRIC's share until you fund it. Press Start again to mine."
                    .into()
            }
            Ok(_) => {
                self.status_line = "The fee pot cannot pay a claim yet, so ELECTRIC waits until \
                    you fund it. Press Start again to start anyway."
                    .into()
            }
            Err(error) => {
                self.status_line = format!(
                    "Could not read the fee pot ({error}). Press Start again to mine anyway."
                )
            }
        }
        self.pot_warned = Some(made_for);
        SetupAction::Continue
    }

    /// Once ELECTRIC has a payout address, its fee pot: made
    /// with a recovery key beside the configuration, so the miner can fund it
    /// before mining starts.
    fn refresh_electric_pot(&mut self) {
        let address = self.config.payout_address.trim();
        if !self.electric_in_use() || self.step != SetupStep::Settings || address.is_empty() {
            return;
        }
        let made_for = format!("{}:{address}", self.config.network.as_str());
        if self
            .electric_pot
            .as_ref()
            .is_some_and(|(made, _)| *made == made_for)
        {
            return;
        }
        // A new pot's balance is read again at Start.
        self.pot_balance = None;
        self.pot_warned = None;
        let Some(path) = self.profile_path.as_deref() else {
            return;
        };
        // Checked before a new key is made, which no previous
        // pot can have used.
        let fallback = crate::electric::miner::previous_pot_possible(&self.config, path);
        let pot = crate::electric::miner::default_pot(&self.config, path).map(|(address, key)| {
            ElectricPot {
                qr: crate::electric::ui::qr_lines(&address).unwrap_or_default(),
                signed: address.clone(),
                address,
                key,
                fallback,
                checking: fallback,
                previous: false,
            }
        });
        self.pot_address = None;
        self.electric_pot = Some((made_for, pot));
    }

    /// What: while ELECTRIC's fee pot shows (ELECTRIC chosen, or a hash
    /// split giving it a share), its balance is read in the background as
    /// soon as the pot is made and every 30 s after, so funding it shows up
    /// before Start.
    /// Why: the balance was read only when Start was pressed.
    /// Look here if: the pot's balance line stays on "Reading its balance".
    fn poll_pot_balance(&mut self) {
        if let Some((made_for, receive)) = &self.pot_read {
            let balance = match receive.try_recv() {
                Ok(balance) => Some(balance),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => None,
            };
            let current = self
                .electric_pot
                .as_ref()
                .is_some_and(|(made, _)| made == made_for);
            // Sent before the balance by the same read.
            let address = self
                .pot_address
                .take()
                .and_then(|receive| receive.try_recv().ok());
            if let (true, Some(balance)) = (current, balance) {
                if let (Ok((_, claims)), Some(_)) = (&balance, &self.pot_warned) {
                    if *claims > 0 {
                        self.status_line = "The fee pot is funded. Press Start to mine.".into();
                    }
                }
                if let Some((_, Ok(pot))) = &mut self.electric_pot {
                    if let Some(previous) = address {
                        pot.show(previous);
                    }
                    pot.checking = false;
                }
                self.pot_balance = Some(balance);
            }
            self.pot_read = None;
            self.pot_read_at = Some(Instant::now());
        }
        if !self.watching_pot()
            || (self.pot_balance.is_some()
                && self
                    .pot_read_at
                    .is_some_and(|at| at.elapsed() < POT_READ_INTERVAL))
        {
            return;
        }
        let (Some(path), Some((made_for, _))) = (self.profile_path.clone(), &self.electric_pot)
        else {
            return;
        };
        let fallback = matches!(&self.electric_pot, Some((_, Ok(pot))) if pot.fallback);
        let (send, receive) = mpsc::channel();
        let (address_send, address_receive) = mpsc::channel();
        let (config, read, choose) = (self.config.clone(), self.pot_reader, self.pot_chooser);
        thread::spawn(move || {
            let balance = if fallback {
                choose(&config, &path).map(|(balance, previous)| {
                    let _ = address_send.send(previous);
                    balance
                })
            } else {
                read(&config, &path)
            };
            let _ = send.send(balance);
        });
        self.pot_read = Some((made_for.clone(), receive));
        self.pot_address = fallback.then_some(address_receive);
    }

    /// ELECTRIC's fee pot shows on the settings page.
    fn watching_pot(&self) -> bool {
        self.electric_in_use()
            && self.step == SetupStep::Settings
            && matches!(self.electric_pot, Some((_, Ok(_))))
    }

    /// Rows of the settings page for the chosen hardware.
    fn settings_rows(&self) -> Vec<SettingsRow> {
        match self.mode {
            // A rig takes its jobs from its coordinator.
            // Its backup coordinators and name in Advanced.
            // A split's rows: one share per token instead of
            // the intensity.
            // ELECTRIC and the split save profiles too.
            MiningMode::Gpu if self.split => {
                let mut rows = vec![SettingsRow::Token, SettingsRow::Gpu, SettingsRow::Address];
                rows.extend((0..self.shares().len() as u8).map(SettingsRow::Share));
                // Both token workers use these saved sources.
                rows.extend([SettingsRow::Fulcrum, SettingsRow::Node]);
                self.with_advanced(rows, vec![SettingsRow::TokenDonation])
            }
            MiningMode::Gpu if self.electric => self.with_advanced(
                vec![
                    SettingsRow::Token,
                    SettingsRow::Gpu,
                    SettingsRow::Address,
                    SettingsRow::Intensity,
                    SettingsRow::Fulcrum,
                    SettingsRow::Node,
                ],
                vec![SettingsRow::TokenDonation],
            ),
            MiningMode::Gpu if self.gpu_join => self.with_advanced(
                vec![
                    SettingsRow::Gpu,
                    SettingsRow::Mining,
                    SettingsRow::PoolAddress,
                    SettingsRow::PoolKey,
                    SettingsRow::Address,
                    SettingsRow::Intensity,
                ],
                vec![SettingsRow::Backups, SettingsRow::RigName],
            ),
            // A farm of the operator's own rigs, and the token
            // donation, in Advanced.
            MiningMode::Gpu => self.with_advanced(
                vec![
                    SettingsRow::Token,
                    SettingsRow::Gpu,
                    SettingsRow::Mining,
                    SettingsRow::Address,
                    SettingsRow::Intensity,
                    SettingsRow::Fulcrum,
                    SettingsRow::Node,
                ],
                [SettingsRow::RigPort]
                    .into_iter()
                    .chain(self.rig_port.map(|_| SettingsRow::RigsOnly))
                    .chain([SettingsRow::TokenDonation])
                    .collect(),
            ),
            // A token instead of BCH needs no node, serves no
            // templates and has its own donation.
            MiningMode::Asic if self.asic_target == 1 => self.with_advanced(
                vec![
                    SettingsRow::AsicTarget,
                    SettingsRow::AsicToken,
                    SettingsRow::Address,
                ],
                vec![
                    SettingsRow::TokenDonation,
                    SettingsRow::StartDifficulty,
                    SettingsRow::Sv1Port,
                    SettingsRow::Sv2Port,
                ],
            ),
            // P2Pool: your own P2Pool node with your node, or
            // someone's P2Pool node to join; "Your templates" chooses.
            MiningMode::Asic
                if self.asic_mining == AsicMining::JoinPool
                    && self.pool_kind == PoolKind::P2PoolV2 =>
            {
                let mut basic = vec![
                    SettingsRow::AsicTarget,
                    SettingsRow::Mining,
                    SettingsRow::PoolKind,
                    SettingsRow::JobDeclaration,
                ];
                if self.own_p2pool {
                    // Your own P2Pool v2 node, linked.
                    basic.extend([SettingsRow::Address, SettingsRow::Node, SettingsRow::Peers]);
                } else {
                    basic.extend([
                        SettingsRow::PoolAddress,
                        SettingsRow::PoolKey,
                        SettingsRow::Address,
                    ]);
                }
                if !self.own_p2pool && self.job_declaration.is_some() {
                    basic.extend([SettingsRow::Node, SettingsRow::P2PoolApi]);
                }
                self.with_advanced(
                    basic,
                    if self.own_p2pool {
                        let mut advanced = vec![SettingsRow::NodeZmq];
                        advanced.extend(self.notices_off().then_some(SettingsRow::NodeP2p));
                        advanced.extend([
                            SettingsRow::Donation,
                            SettingsRow::P2PoolDonation,
                            SettingsRow::Sv1Port,
                            SettingsRow::FallbackPools,
                        ]);
                        advanced
                    } else {
                        vec![
                            SettingsRow::Backups,
                            SettingsRow::P2PoolScreens,
                            SettingsRow::Donation,
                            SettingsRow::Sv1Port,
                            SettingsRow::Sv2Port,
                        ]
                    },
                )
            }
            // Server options in the Advanced section.
            // "Your templates" (Job Declaration) is in the main
            // rows, with its node row while it is on.
            MiningMode::Asic if self.asic_mining == AsicMining::JoinPool => self.with_advanced(
                [
                    SettingsRow::AsicTarget,
                    SettingsRow::Mining,
                    SettingsRow::PoolKind,
                    SettingsRow::JobDeclaration,
                    SettingsRow::PoolAddress,
                    SettingsRow::PoolKey,
                    SettingsRow::Address,
                ]
                .into_iter()
                .chain(self.job_declaration.map(|_| SettingsRow::Node))
                .collect(),
                // The start difficulty is where translated devices start at
                // the pool: the declared hashrate derives from it.
                [SettingsRow::Backups, SettingsRow::PoolUser]
                    .into_iter()
                    .chain(self.job_declaration.map(|_| SettingsRow::NodeZmq))
                    .chain(self.job_declaration.map(|_| SettingsRow::VerifyNode))
                    .chain([
                        SettingsRow::Donation,
                        SettingsRow::StartDifficulty,
                        SettingsRow::Sv1Port,
                        SettingsRow::Sv2Port,
                    ])
                    .collect(),
            ),
            MiningMode::Asic => self.with_advanced(
                vec![
                    SettingsRow::AsicTarget,
                    SettingsRow::Mining,
                    SettingsRow::Address,
                    SettingsRow::Node,
                ],
                vec![
                    SettingsRow::Donation,
                    SettingsRow::StartDifficulty,
                    SettingsRow::Sv1Port,
                    SettingsRow::Sv2Port,
                    SettingsRow::Templates,
                    SettingsRow::NodeZmq,
                    SettingsRow::FallbackPools,
                    SettingsRow::Fulcrum,
                ],
            ),
            // A GPU pool's fee is always mining time.
            // Its fee address, port and donation in Advanced.
            // One kind of GPU pool, so no mode row.
            MiningMode::Pool if self.pool_target == 1 => self.with_advanced(
                vec![
                    SettingsRow::Address,
                    SettingsRow::Fulcrum,
                    SettingsRow::Node,
                    SettingsRow::PoolFee,
                ],
                vec![
                    SettingsRow::FeeAddress,
                    SettingsRow::RigPort,
                    SettingsRow::TokenDonation,
                ],
            ),
            // P2Pool builds the jobs and sets the
            // difficulty, so no fee source, start difficulty, templates or
            // miners' templates; P2Pool's own donation, fallback pools and,
            // linked, your peers instead.
            MiningMode::Pool if self.pool_mode.p2pool() => {
                let mut basic = vec![
                    SettingsRow::PoolMode,
                    SettingsRow::Address,
                    SettingsRow::Node,
                    SettingsRow::PoolFee,
                ];
                basic.extend((self.pool_mode == PoolMode::P2PoolV2).then_some(SettingsRow::Peers));
                let mut advanced = vec![
                    SettingsRow::FeeAddress,
                    SettingsRow::PoolName,
                    SettingsRow::Sv1Port,
                    SettingsRow::Sv2Port,
                    SettingsRow::NodeZmq,
                ];
                advanced.extend(self.notices_off().then_some(SettingsRow::NodeP2p));
                advanced.extend([
                    SettingsRow::Donation,
                    SettingsRow::P2PoolDonation,
                    SettingsRow::FallbackPools,
                ]);
                self.with_advanced(basic, advanced)
            }
            MiningMode::Pool => self.with_advanced(
                vec![
                    SettingsRow::PoolMode,
                    SettingsRow::Address,
                    SettingsRow::Node,
                    SettingsRow::PoolFee,
                ],
                vec![
                    SettingsRow::FeeFrom,
                    SettingsRow::FeeAddress,
                    SettingsRow::PoolName,
                    SettingsRow::StartDifficulty,
                    SettingsRow::Sv1Port,
                    SettingsRow::Sv2Port,
                    SettingsRow::Templates,
                    SettingsRow::NodeZmq,
                    SettingsRow::AcceptJd,
                    SettingsRow::Donation,
                ],
            ),
        }
    }

    // The Advanced section
    // What: the ASIC modes' server options sit in an Advanced section under
    // the main rows: ports, start difficulty, the donation, backup pools and
    // the pool username, and an ASIC pool's fee source, fee address and name.
    // It opens with Enter or Left/Right on its header, and by itself when a
    // check sends the cursor to one of its rows.
    // Why: the operator could not find the pool settings; several existed
    // only as command-line flags.
    // Look here if: a row is missing from a mode, or Start points at a row
    // that is not shown.
    /// The mode's rows, then the Advanced header and, while it is open, its
    /// rows, then the profile name and Start.
    fn with_advanced(
        &self,
        basic: Vec<SettingsRow>,
        advanced: Vec<SettingsRow>,
    ) -> Vec<SettingsRow> {
        let mut rows = basic;
        rows.push(SettingsRow::Network);
        rows.push(SettingsRow::Advanced);
        if self.advanced_open {
            rows.extend(advanced);
            rows.push(SettingsRow::AutoUpdate);
        }
        rows.extend([SettingsRow::ProfileName, SettingsRow::Start]);
        rows
    }

    /// Opens or closes the Advanced section, keeping the cursor on its
    /// header.
    fn toggle_advanced(&mut self) {
        self.advanced_open = !self.advanced_open;
        self.donation_shown = false;
        if let Some(index) = self
            .settings_rows()
            .iter()
            .position(|row| *row == SettingsRow::Advanced)
        {
            self.settings_row = index;
        }
    }

    /// The server options the setup starts the ASIC server with.
    fn server_options(&self) -> ServerOptions {
        ServerOptions {
            sv1_port: self.sv1_port,
            sv2_port: self.sv2_port,
            sv2_door: self.sv2_door,
            start_difficulty: self.start_difficulty,
            backups: self.backups.clone(),
            pool_user: Some(self.pool_user.trim().to_owned()).filter(|user| !user.is_empty()),
            template_port: self.template_port,
            node_zmq: Some(self.node_zmq.trim().to_owned()).filter(|value| !value.is_empty()),
            job_declaration: self.job_declaration,
            p2pool_prepare_api: Some(self.p2pool_prepare_api.trim().to_owned()).filter(|v| {
                !v.is_empty()
                    && self.pool_kind == PoolKind::P2PoolV2
                    && !self.own_p2pool
                    && self.job_declaration.is_some()
            }),
            jd_verify_node: Some(self.jd_verify_node.trim().to_owned()).filter(|v| {
                !v.is_empty()
                    && self.pool_kind != PoolKind::P2PoolV2
                    && self.job_declaration.is_some()
            }),
            p2pool_api: Some(self.p2pool_api.trim().to_owned()).filter(|v| {
                !v.is_empty() && self.pool_kind == PoolKind::P2PoolV2 && !self.own_p2pool
            }),
            accept_job_declaration: self.accept_jd,
            fallback_pools: self.fallback_pools.clone(),
            asic_token: self
                .chosen_asic_token()
                .filter(|_| self.mode == MiningMode::Asic && self.asic_target == 1)
                .map(|token| token.name.to_owned()),
            rig_name: Some(self.rig_name.trim().to_owned()).filter(|name| !name.is_empty()),
            rig_port: self.rig_port,
            rigs_only: self.rigs_only && self.rig_port.is_some(),
        }
    }

    /// What the TokenDonation row sets: an ASIC-exclusive
    /// token's donation, or in the GPU modes the GPU token's; its name, the
    /// donation and its default.
    fn token_donation_terms(
        &self,
    ) -> Option<(
        String,
        crate::donation::TokenDonation,
        crate::donation::TokenDonation,
    )> {
        if self.mode == MiningMode::Asic {
            return self.chosen_asic_token().map(|token| {
                (
                    token.name.to_owned(),
                    self.asic_token_donation(token),
                    token.donation_default,
                )
            });
        }
        if self.electric || self.split {
            let default = crate::electric::DONATION_DEFAULT;
            return Some((
                if self.split {
                    "PHOTON + ELECTRIC"
                } else {
                    "ELECTRIC"
                }
                .into(),
                self.config
                    .token_donations
                    .get(if self.electric {
                        "ELECTRIC"
                    } else {
                        self.config.token.as_str()
                    })
                    .copied()
                    .or(self.config.token_donation)
                    .unwrap_or(default)
                    .raised_to(default),
                default,
            ));
        }
        Some((
            self.config.token.as_str().to_owned(),
            self.config.token_donation(),
            self.config.token.donation_default(),
        ))
    }

    /// The chosen ASIC-exclusive token, if the network has any.
    fn chosen_asic_token(&self) -> Option<AsicToken> {
        let tokens = (self.asic_tokens)(self.config.network);
        tokens
            .get(self.asic_token.min(tokens.len().saturating_sub(1)))
            .copied()
    }

    /// The chosen token's donation: the saved one, or its default.
    fn asic_token_donation(&self, token: AsicToken) -> crate::donation::TokenDonation {
        self.config.token_donation.unwrap_or(token.donation_default)
    }

    /// Job Declaration mode and whether the miner permits pool templates.
    fn cycle_job_declaration(&mut self, forward: bool) {
        use crate::config::SavedDeclaration::{Coinbase, CoinbaseRequired, Full, FullRequired};
        const ORDER: [Option<crate::config::SavedDeclaration>; 5] = [
            None,
            Some(Full),
            Some(Coinbase),
            Some(FullRequired),
            Some(CoinbaseRequired),
        ];
        let index = ORDER
            .iter()
            .position(|mode| *mode == self.job_declaration)
            .unwrap_or(0);
        self.job_declaration =
            ORDER[(index + if forward { 1 } else { ORDER.len() - 1 }) % ORDER.len()];
    }

    /// Accepting miners' templates off, in both modes, Full-Template only,
    /// then Coinbase-only only, in turn.
    fn cycle_accept_jd(&mut self, forward: bool) {
        use crate::config::SavedAccept::{Both, Coinbase, Full};
        const ORDER: [Option<crate::config::SavedAccept>; 4] =
            [None, Some(Both), Some(Full), Some(Coinbase)];
        let index = ORDER
            .iter()
            .position(|mode| *mode == self.accept_jd)
            .unwrap_or(0);
        self.accept_jd = ORDER[(index + if forward { 1 } else { ORDER.len() - 1 }) % ORDER.len()];
    }

    /// Serving templates on and off, on the network's template port, which
    /// must differ from the SV1 and SV2 ports.
    fn toggle_templates(&mut self) {
        self.template_port = match self.template_port {
            Some(_) => None,
            None => {
                let port = self.config.network.template_port();
                if port == self.sv1_port || port == self.sv2_port {
                    self.status_line =
                        format!("Port {port} is the SV1 or SV2 port; change that port first.");
                    return;
                }
                Some(port)
            }
        };
    }

    /// The server this setup starts, if not GPU mining.
    fn server_setup(&self) -> Option<ServerSetup> {
        match self.mode {
            MiningMode::Gpu if self.gpu_join => Some(ServerSetup::JoinGpuPool {
                address: self.join_address.trim().to_owned(),
                key: self.join_key.trim().to_owned(),
            }),
            MiningMode::Gpu => None,
            // A token instead of BCH is mined by this server.
            MiningMode::Asic if self.asic_target == 1 => Some(ServerSetup::Solo),
            // P2Pool, joined or your own.
            MiningMode::Asic
                if self.asic_mining == AsicMining::JoinPool
                    && self.pool_kind == PoolKind::P2PoolV2 =>
            {
                Some(if self.own_p2pool {
                    ServerSetup::OwnP2Pool
                } else {
                    let payout = self.config.payout_address.trim();
                    ServerSetup::JoinP2Pool {
                        address: self.join_address.trim().to_owned(),
                        key: self.join_key.trim().to_owned(),
                        identity: match crate::tx::p2pool_share_address(payout) {
                            Ok(share) => format!("{payout},p2p={share}"),
                            Err(_) => payout.to_owned(),
                        },
                    }
                })
            }
            MiningMode::Asic if self.asic_mining == AsicMining::JoinPool => {
                Some(ServerSetup::JoinPool {
                    address: self.join_address.trim().to_owned(),
                    key: self.join_key.trim().to_owned(),
                })
            }
            MiningMode::Asic => Some(ServerSetup::Solo),
            MiningMode::Pool if self.pool_target == 1 => Some(ServerSetup::GpuPool {
                fee: self.pool_fee,
                address: Some(self.pool_fee_address.trim().to_owned()).filter(|a| !a.is_empty()),
            }),
            MiningMode::Pool if self.pool_mode.p2pool() => Some(ServerSetup::P2PoolPool {
                fee: self.pool_fee,
                address: Some(self.pool_fee_address.trim().to_owned()).filter(|a| !a.is_empty()),
                tag: Some(self.pool_tag.trim().to_owned()).filter(|t| !t.is_empty()),
                standalone: self.pool_mode == PoolMode::NonCustodial,
            }),
            MiningMode::Pool => Some(ServerSetup::Public {
                fee: self.pool_fee,
                mode: self.pool_fee_mode,
                address: Some(self.pool_fee_address.trim().to_owned()).filter(|a| !a.is_empty()),
                tag: Some(self.pool_tag.trim().to_owned()).filter(|t| !t.is_empty()),
            }),
        }
    }

    // The join adapter's SV2 door
    // What: a setup that works at a remote pool (`--upstream`) without Job
    // Declaration serves no SV2 of its own until its door (`--listen`) is
    // opened, so the SV2 door row shows only for it.
    // Why: every other mode binds its SV2 server always, Job Declaration
    // at a pool included (the server builds the jobs there), and a toggle
    // there would have no effect.
    // Look here if: the SV2 door row shows in a mode without an upstream
    // or under Job Declaration, or stops showing for a pool join.
    fn joins_remote_pool(&self) -> bool {
        self.job_declaration.is_none()
            && matches!(
                self.server_setup(),
                Some(ServerSetup::JoinPool { .. } | ServerSetup::JoinP2Pool { .. })
            )
    }

    // Your own P2Pool's settings
    // What: a Non-custodial Pool, P2Pool v2 and your own P2Pool v2 node
    // (Join a pool) run P2Pool here: its own donation, the node's P2P
    // address while block notices are off (Knuth and other nodes without
    // ZMQ), and, linked, your peers. They reach the server through the
    // started configuration (`RuntimeConfig::p2pool`) and are saved with
    // the profile (`SavedConfig::p2pool`); the peers in P2Pool's own
    // settings.
    // Why: the server took them as flags (#95) but the setup could not
    // set them, and it refused block notices off for P2Pool.
    // Look here if: a P2Pool row has no effect, or does not reopen.
    /// The setup runs its own P2Pool.
    fn runs_p2pool(&self) -> bool {
        matches!(
            self.server_setup(),
            Some(ServerSetup::OwnP2Pool | ServerSetup::P2PoolPool { .. })
        )
    }

    /// Its own P2Pool is linked with other P2Pool servers (P2Pool v2).
    fn p2pool_linked(&self) -> bool {
        match self.server_setup() {
            Some(ServerSetup::OwnP2Pool) => true,
            Some(ServerSetup::P2PoolPool { standalone, .. }) => !standalone,
            _ => false,
        }
    }

    /// The node's ZMQ block notices are off.
    fn notices_off(&self) -> bool {
        self.node_zmq.trim().eq_ignore_ascii_case("off")
    }

    /// What the setup's own P2Pool runs with; `None` when it runs none.
    fn p2pool_settings(&self) -> Option<crate::config::SavedP2Pool> {
        let standalone = match self.server_setup()? {
            ServerSetup::P2PoolPool { standalone, .. } => standalone,
            ServerSetup::OwnP2Pool => false,
            _ => return None,
        };
        Some(crate::config::SavedP2Pool {
            donation: self.config.p2pool.donation,
            standalone,
            node_p2p: self
                .config
                .p2pool
                .node_p2p
                .clone()
                .filter(|_| self.notices_off()),
        })
    }

    /// P2Pool's own donation: the one set, or its default 1%.
    fn p2pool_donation(&self) -> crate::donation::bch::BchDonation {
        self.config.p2pool.donation.unwrap_or_else(|| {
            crate::donation::bch::BchDonation::try_from(P2POOL_DONATION_DEFAULT_BPS)
                .expect("P2Pool's default donation")
        })
    }

    /// The node's usual P2P address, as P2Pool takes it without one set:
    /// the first node's host with the network's P2P port (8333, or 48333
    /// on Chipnet).
    fn default_node_p2p(&self) -> Option<String> {
        let url = self.config.custom_node_endpoints().first().copied()?;
        let (host, _) = crate::node::node_host_port(url).ok()?;
        let host = if host.contains(':') {
            format!("[{host}]")
        } else {
            host
        };
        let port = match self.config.network {
            MiningNetwork::Mainnet => 8333,
            MiningNetwork::Chipnet => 48333,
        };
        Some(format!("{host}:{port}"))
    }

    /// The node's P2P address P2Pool hears of new blocks on: the one set,
    /// or the usual one.
    fn node_p2p(&self) -> Option<String> {
        self.config
            .p2pool
            .node_p2p
            .clone()
            .or_else(|| self.default_node_p2p())
    }

    /// P2Pool hears of new blocks: from the node's ZMQ notices, or with
    /// them off from its P2P port, when that address is known.
    fn p2pool_hears_blocks(&self) -> bool {
        !self.notices_off() || self.node_p2p().is_some()
    }

    /// Start's answer when it does not: the P2P address row, to type it.
    fn open_node_p2p(&mut self) {
        self.status_line = "With block notices off, P2Pool hears of new blocks on your node's \
                            P2P port: enter it as HOST:PORT."
            .into();
        self.open_settings(SettingsRow::NodeP2p);
    }

    /// The first node's client when its check found one P2Pool's startup
    /// check refuses (anything but Bitcoin Cash Node), such as Knuth.
    fn p2pool_refused_node(&self) -> Option<String> {
        let url = self
            .sources
            .list(self.config.network, ConnectionKind::Node)
            .first()?;
        match self.node_checks.get(url)? {
            crate::node::NodeCheck::Ready { info, .. }
                if !info.client.starts_with("Bitcoin Cash Node") =>
            {
                Some(info.client.clone())
            }
            _ => None,
        }
    }

    // Profiles keep their mode
    // What: the setup's mode and pool values go into the profile, and opening
    // the profile puts them back.
    // Why: every profile reopened as GPU mining, so pool and ASIC rows and
    // values were lost.
    // Look here if: a reopened profile shows the wrong mode or pool values.
    /// The mode and pool values a profile saves; `None` for plain GPU mining.
    fn saved_server(&self) -> Option<SavedServer> {
        let text = |value: &str| Some(value.trim().to_owned()).filter(|v| !v.is_empty());
        // An ASIC server's Advanced values are saved too.
        let asic = matches!(self.mode, MiningMode::Asic | MiningMode::Pool)
            && !(self.mode == MiningMode::Pool && self.pool_target == 1);
        let options = self.server_options();
        let ports = |port: u16, default: u16| Some(port).filter(|port| asic && *port != default);
        let join = text(&self.join_address);
        let joining = |mode| SavedServer {
            mode,
            join: join.clone(),
            join_key: text(&self.join_key),
            pool_fee: None,
            fee_mode: None,
            fee_address: None,
            pool_tag: None,
            sv1_port: ports(options.sv1_port, DEFAULT_SV1_PORT),
            sv2_port: ports(options.sv2_port, DEFAULT_SV2_PORT),
            // The SV2 door is saved for a pool join with an address to
            // join; your own P2Pool node has none.
            sv2_door: options.sv2_door && mode == SavedMode::AsicJoin && join.is_some(),
            start_difficulty: options.start_difficulty.filter(|_| asic),
            backups: if asic {
                options.backups.clone()
            } else {
                Vec::new()
            },
            pool_user: options.pool_user.clone().filter(|_| asic),
            tp_port: None,
            // Each saved in its own mode.
            job_declaration: options
                .job_declaration
                .filter(|_| mode == SavedMode::AsicJoin),
            p2pool_prepare_api: options
                .p2pool_prepare_api
                .clone()
                .filter(|_| mode == SavedMode::AsicJoin),
            jd_verify_node: options
                .jd_verify_node
                .clone()
                .filter(|_| mode == SavedMode::AsicJoin),
            // Saved with a node to join only, as the profile's check asks.
            p2pool_api: options
                .p2pool_api
                .clone()
                .filter(|_| mode == SavedMode::AsicJoin && join.is_some()),
            accept_job_declaration: None,
            fallback_pools: Vec::new(),
            asic_token: None,
            rig_name: None,
            rig_port: None,
            rigs_only: false,
            node_zmq: None,
        };
        // GPUs coordinating the operator's own rigs.
        if self.mode == MiningMode::Gpu && !self.gpu_join {
            return options.rig_port.map(|port| SavedServer {
                join: None,
                join_key: None,
                rig_port: Some(port),
                rigs_only: options.rigs_only,
                ..joining(SavedMode::GpuFarm)
            });
        }
        // A token serves no templates and has no fallback pools.
        let bch = options.asic_token.is_none();
        Some(match self.server_setup()? {
            ServerSetup::JoinGpuPool { .. } => SavedServer {
                backups: options.backups.clone(),
                rig_name: options.rig_name.clone(),
                ..joining(SavedMode::GpuRig)
            },
            // Job Declaration builds jobs from the node, so its
            // block notices are kept with it.
            ServerSetup::JoinPool { .. } => SavedServer {
                node_zmq: options
                    .node_zmq
                    .clone()
                    .filter(|_| options.job_declaration.is_some()),
                ..joining(SavedMode::AsicJoin)
            },
            // P2Pool is saved as joining a pool, which every
            // build reads; that it is P2Pool is kept in profile-choices.json.
            ServerSetup::JoinP2Pool { .. } => SavedServer {
                pool_user: None,
                ..joining(SavedMode::AsicJoin)
            },
            // With P2Pool's settings beside it
            // (`profile_settings`), and its fallback pools.
            ServerSetup::OwnP2Pool => SavedServer {
                join: None,
                join_key: None,
                sv2_door: false,
                backups: Vec::new(),
                pool_user: None,
                job_declaration: None,
                node_zmq: options.node_zmq.clone(),
                fallback_pools: options.fallback_pools.clone(),
                ..joining(SavedMode::AsicJoin)
            },
            // An ASIC pool with P2Pool's settings beside
            // it; P2Pool sets the difficulty and builds the jobs.
            ServerSetup::P2PoolPool {
                fee, address, tag, ..
            } => SavedServer {
                mode: SavedMode::AsicPool,
                join: None,
                join_key: None,
                pool_fee: Some(fee),
                fee_mode: Some(crate::donation::bch::FeeMode::Coinbase),
                fee_address: address,
                pool_tag: tag,
                start_difficulty: None,
                backups: Vec::new(),
                pool_user: None,
                node_zmq: options.node_zmq.clone(),
                fallback_pools: options.fallback_pools.clone(),
                ..joining(SavedMode::AsicPool)
            },
            ServerSetup::Solo => SavedServer {
                join: None,
                join_key: None,
                backups: Vec::new(),
                pool_user: None,
                tp_port: options.template_port.filter(|_| bch),
                node_zmq: options.node_zmq.clone().filter(|_| bch),
                fallback_pools: if bch {
                    options.fallback_pools.clone()
                } else {
                    Vec::new()
                },
                asic_token: options.asic_token.clone(),
                ..joining(SavedMode::AsicSolo)
            },
            ServerSetup::GpuPool { fee, address } => SavedServer {
                mode: SavedMode::GpuPool,
                join: None,
                join_key: None,
                pool_fee: Some(fee),
                fee_mode: None,
                fee_address: address,
                pool_tag: None,
                rig_port: options.rig_port.filter(|port| *port != DEFAULT_RIG_PORT),
                ..joining(SavedMode::GpuPool)
            },
            ServerSetup::Public {
                fee,
                mode,
                address,
                tag,
            } => SavedServer {
                mode: SavedMode::AsicPool,
                join: None,
                join_key: None,
                pool_fee: Some(fee),
                fee_mode: Some(mode),
                fee_address: address,
                pool_tag: tag,
                backups: Vec::new(),
                pool_user: None,
                tp_port: options.template_port,
                node_zmq: options.node_zmq.clone(),
                accept_job_declaration: options.accept_job_declaration,
                ..joining(SavedMode::AsicPool)
            },
        })
    }

    /// Puts a profile's mode and pool values back; `None` is plain GPU
    /// mining. Values the profile does not hold go back to their defaults.
    fn apply_saved_server(&mut self, server: Option<&SavedServer>) {
        let defaults = SetupFlow::server_defaults();
        self.gpu_join = false;
        self.asic_mining = AsicMining::Solo;
        self.pool_target = 0;
        // `apply_saved_p2pool` puts a profile's P2Pool back.
        self.pool_mode = PoolMode::PublicSolo;
        self.pool_kind = PoolKind::Normal;
        self.own_p2pool = false;
        self.join_address.clear();
        self.join_key.clear();
        self.pool_fee = defaults.0;
        self.pool_fee_mode = defaults.1;
        self.pool_fee_address.clear();
        self.pool_tag.clear();
        self.advanced_open = false;
        self.donation_shown = false;
        self.start_difficulty = None;
        self.sv1_port = DEFAULT_SV1_PORT;
        self.sv2_port = DEFAULT_SV2_PORT;
        self.sv2_door = false;
        self.template_port = None;
        self.backups.clear();
        self.pool_user.clear();
        self.job_declaration = None;
        self.p2pool_prepare_api.clear();
        self.jd_verify_node.clear();
        self.p2pool_api.clear();
        self.accept_jd = None;
        self.fallback_pools.clear();
        self.asic_target = 0;
        self.asic_token = 0;
        self.rig_port = None;
        self.rigs_only = false;
        self.rig_name.clear();
        self.node_zmq.clear();
        let Some(server) = server else {
            self.mode = MiningMode::Gpu;
            return;
        };
        self.mode = match server.mode {
            SavedMode::GpuRig => {
                self.gpu_join = true;
                MiningMode::Gpu
            }
            SavedMode::AsicSolo => MiningMode::Asic,
            SavedMode::AsicJoin => {
                self.asic_mining = AsicMining::JoinPool;
                MiningMode::Asic
            }
            SavedMode::AsicPool => MiningMode::Pool,
            SavedMode::GpuPool => {
                self.pool_target = 1;
                MiningMode::Pool
            }
            SavedMode::GpuFarm => MiningMode::Gpu,
        };
        self.rig_port = server.rig_port;
        self.rigs_only = server.rigs_only;
        self.rig_name = server.rig_name.clone().unwrap_or_default();
        self.join_address = server.join.clone().unwrap_or_default();
        self.join_key = server.join_key.clone().unwrap_or_default();
        self.pool_fee = server.pool_fee.unwrap_or(defaults.0);
        self.pool_fee_mode = server.fee_mode.unwrap_or(defaults.1);
        self.pool_fee_address = server.fee_address.clone().unwrap_or_default();
        self.pool_tag = server.pool_tag.clone().unwrap_or_default();
        self.start_difficulty = server.start_difficulty;
        self.sv1_port = server.sv1_port.unwrap_or(DEFAULT_SV1_PORT);
        self.sv2_port = server.sv2_port.unwrap_or(DEFAULT_SV2_PORT);
        self.sv2_door = server.sv2_door;
        self.template_port = server.tp_port;
        self.backups = server.backups.clone();
        self.pool_user = server.pool_user.clone().unwrap_or_default();
        self.job_declaration = server.job_declaration;
        self.p2pool_prepare_api = server.p2pool_prepare_api.clone().unwrap_or_default();
        self.jd_verify_node = server.jd_verify_node.clone().unwrap_or_default();
        self.p2pool_api = server.p2pool_api.clone().unwrap_or_default();
        self.accept_jd = server.accept_job_declaration;
        self.fallback_pools = server.fallback_pools.clone();
        self.node_zmq = server.node_zmq.clone().unwrap_or_default();
        // A token no longer registered leaves the list empty or
        // on its first token; Start then says so.
        if let Some(name) = &server.asic_token {
            self.asic_target = 1;
            self.asic_token = (self.asic_tokens)(self.config.network)
                .iter()
                .position(|token| token.name == name)
                .unwrap_or(0);
        }
    }

    /// A profile's own P2Pool puts its mode back: an ASIC
    /// pool's Non-custodial Pool (standalone) or P2Pool v2, or Join a
    /// pool's own P2Pool v2 node. Its donation and the node's P2P address
    /// came back with the configuration.
    fn apply_saved_p2pool(&mut self, p2pool: Option<&crate::config::SavedP2Pool>) {
        let Some(p2pool) = p2pool else {
            return;
        };
        match self.mode {
            MiningMode::Pool if self.pool_target == 0 => {
                self.pool_mode = if p2pool.standalone {
                    PoolMode::NonCustodial
                } else {
                    PoolMode::P2PoolV2
                };
            }
            MiningMode::Asic if self.asic_mining == AsicMining::JoinPool => {
                self.pool_kind = PoolKind::P2PoolV2;
                self.own_p2pool = true;
                self.job_declaration = None;
            }
            _ => {}
        }
    }

    /// The profile the setup saves: the configuration, the
    /// mode and pool values, and a token's own donation.
    /// And its own P2Pool's settings.
    fn profile_settings(&self) -> SavedConfig {
        let mut settings =
            SavedConfig::from_effective(self.prefer.as_str(), &self.saved_choice(), &self.config);
        // Servers and nodes live in the shared per-network store.
        settings.fulcrum = None;
        settings.node_rpc = None;
        // ELECTRIC and the split mine on this computer's GPUs.
        settings.server = if self.mode == MiningMode::Gpu && (self.electric || self.split) {
            None
        } else {
            self.saved_server()
        };
        settings.p2pool = settings
            .server
            .as_ref()
            .and_then(|_| self.p2pool_settings());
        // A token's donation is measured against its own default, not the
        // GPU token's.
        if let Some(token) = self.chosen_asic_token().filter(|_| {
            settings
                .server
                .as_ref()
                .is_some_and(|s| s.asic_token.is_some())
        }) {
            let donation = self.asic_token_donation(token);
            settings.token_donation_bps = (donation != token.donation_default).then_some(donation);
        }
        settings
    }

    /// A new pool's fee and where it comes from, before anyone changes them.
    fn server_defaults() -> (
        crate::donation::bch::BchDonation,
        crate::donation::bch::FeeMode,
    ) {
        (
            "1".parse().expect("fee"),
            crate::donation::bch::FeeMode::Coinbase,
        )
    }

    fn current_row(&self) -> SettingsRow {
        let rows = self.settings_rows();
        rows[self.settings_row.min(rows.len() - 1)]
    }

    fn open_settings(&mut self, row: SettingsRow) {
        self.step = SetupStep::Settings;
        self.share_editing = false;
        self.pot_view = false;
        // A row inside the closed Advanced section opens it.
        if !self.settings_rows().contains(&row) {
            self.advanced_open = true;
        }
        self.settings_row = self
            .settings_rows()
            .iter()
            .position(|candidate| *candidate == row)
            .unwrap_or(0);
    }

    /// Puts the saved connections of the selected network on the config, then
    /// any command-line connection overrides on top.
    /// With this computer's Fulcrum server and
    /// node when the session uses them unasked (`fulcrum_used_here`,
    /// `node_used_here`), on the config only.
    fn apply_connections(&mut self) -> Result<(), String> {
        // Taken as applied even if a step below fails, so a look's poll
        // does not try again on every draw.
        let here = self.sources_here();
        self.applied_here = here.clone();
        self.sources.apply_to_runtime(&mut self.config)?;
        let network = self.config.network;
        if let (_, Some(url)) = &here {
            let mut servers = self.sources.list(network, ConnectionKind::Fulcrum).to_vec();
            servers.push(url.clone());
            // A server here that the config refuses is left out: the saved
            // ones stay, and the setup is never blocked by it.
            if self.config.set_fulcrum_url(&servers.join(",")).is_err() {
                self.sources.apply_to_runtime(&mut self.config)?;
            }
        }
        if let (Some(url), _) = &here {
            self.config.set_node_url(url)?;
        }
        if let Some(url) = &self.overrides.fulcrum {
            self.config.set_fulcrum_url(url)?;
        }
        if let Some(url) = &self.overrides.node_rpc {
            self.config.set_node_url(url)?;
        }
        Ok(())
    }

    /// Change only the setup draft. Do not reinterpret a payout
    /// address or reuse a pot balance/read from the previous network.
    fn toggle_network(&mut self) {
        let next = match self.config.network {
            MiningNetwork::Mainnet => MiningNetwork::Chipnet,
            MiningNetwork::Chipnet => MiningNetwork::Mainnet,
        };
        self.config.set_network(next);
        self.token_selected = 0;
        self.token_input.clear();
        self.asic_token = 0;
        self.share_editing = false;
        self.electric_pot = None;
        self.pot_balance = None;
        self.pot_warned = None;
        self.pot_read = None;
        self.pot_address = None;
        self.pot_read_at = None;
        // A manually selected different network must not carry CLI sources
        // that were supplied for the old network into the new profile.
        self.overrides.fulcrum = None;
        self.overrides.node_rpc = None;
        self.overrides.network = None;
        // This computer, for the new network.
        self.look_here();
        self.status_line = match self.apply_connections() {
            Err(error) => error,
            Ok(()) => format!(
                "{} selected. Check the payout address before starting; existing pot funds stay on their original network.",
                network_label(next)
            ),
        };
        self.refresh_electric_pot();
    }

    fn begin_edit(&mut self, field: TextField, value: String) {
        self.editing = Some(field);
        self.text_input = value;
        self.status_line.clear();
    }

    /// Loads a saved profile and opens its settings with Start selected.
    /// The choices this setup keeps beside its profile.
    fn profile_choices(&self) -> ProfileChoices {
        let p2pool = self.mode == MiningMode::Asic
            && self.asic_target == 0
            && self.asic_mining == AsicMining::JoinPool
            && self.pool_kind == PoolKind::P2PoolV2;
        let gpu = self.mode == MiningMode::Gpu;
        ProfileChoices {
            electric_pot_mode: self.config.electric_pot_mode,
            electric_pot_chosen: self.config.electric_pot_choice().is_some(),
            token_donations: self.config.token_donations.clone(),
            p2pool,
            own_p2pool: p2pool && self.own_p2pool,
            electric: gpu && self.electric,
            split: if gpu && self.split {
                self.shares()
                    .iter()
                    .filter(|(_, share)| *share > 0)
                    .map(|(token, share)| format!("{}={share}", token.name()))
                    .collect()
            } else {
                Vec::new()
            },
        }
    }

    /// Puts a profile's kept choices back.
    fn apply_choices(&mut self, choices: &ProfileChoices) {
        self.config.choose_electric_pot(choices.electric_pot());
        self.config.token_donations = choices.token_donations.clone();
        self.config.token_donation = self
            .config
            .token_donations
            .get(self.config.token.as_str())
            .copied()
            .or(self.config.token_donation);
        self.electric = false;
        self.split = false;
        if self.mode == MiningMode::Gpu {
            self.token_input.clear();
            if choices.electric && self.electric_listed() {
                self.electric = true;
                self.token_selected = self.matching_tokens().len();
            } else if !choices.split.is_empty() && self.split_listed() {
                if let Ok(shares) =
                    crate::hash_split::Shares::parse(&choices.split, self.config.network)
                {
                    self.split = true;
                    self.split_shares = Some(shares);
                    self.token_selected = self.split_index();
                }
            }
        }
        if choices.p2pool
            && self.mode == MiningMode::Asic
            && self.asic_mining == AsicMining::JoinPool
        {
            self.pool_kind = PoolKind::P2PoolV2;
            self.own_p2pool = choices.own_p2pool;
            if self.own_p2pool {
                self.job_declaration = None;
            }
        }
    }

    fn open_profile(&mut self, index: usize) -> Result<(), String> {
        let profile = self
            .profiles
            .profiles
            .get(index)
            .ok_or("profile no longer exists")?
            .clone();
        let mut config = RuntimeConfig::default();
        profile.settings.apply_to_runtime(&mut config)?;
        self.overrides.apply(&mut config)?;
        // Profiles saved before several GPUs could mine name one engine and
        // ordinal, such as cuda and 0; they still find that GPU.
        let backend = profile
            .settings
            .backend
            .as_deref()
            .and_then(|value| BackendKind::parse(value).ok())
            .unwrap_or(BackendKind::Auto);
        if let Some(chosen) = self.choice_for(backend, &profile.settings.device_selection()) {
            self.set_choice(chosen);
        }
        if let Some(gpus) = &self.overrides.gpus {
            let chosen: Vec<bool> = self
                .devices
                .iter()
                .map(|device| gpus.contains(&(device.backend, device.index)))
                .collect();
            if chosen.contains(&true) {
                self.set_choice(chosen);
            }
        }
        self.config = config;
        // This computer, for the profile's network.
        self.look_here();
        self.apply_connections()?;
        // The profile reopens in its own mode.
        self.apply_saved_server(profile.settings.server.as_ref());
        // With its own P2Pool.
        self.apply_saved_p2pool(profile.settings.p2pool.as_ref());
        // And with the choices kept beside it.
        if let Some(path) = self.profile_path.clone() {
            let choices = ProfileChoices::load(&path)
                .remove(&profile.name)
                .unwrap_or_default();
            self.apply_choices(&choices);
        }
        self.active_profile = Some(index);
        self.profile_name_input = profile.name.clone();
        self.open_settings(SettingsRow::Start);
        self.status_line = format!(
            "Loaded \u{201c}{}\u{201d}. Press Enter to start mining, or change a setting first.",
            profile.name
        );
        Ok(())
    }

    /// The Token row opens the token list on the current token.
    /// An open profile stays open, so Start saves the new token into it.
    fn open_token_list(&mut self) {
        self.token_input.clear();
        self.token_selected = if self.split {
            self.split_index()
        } else if self.electric {
            self.matching_tokens().len()
        } else {
            self.matching_tokens()
                .iter()
                .position(|token| *token == self.config.token)
                .unwrap_or(0)
        };
        self.status_line.clear();
        self.step = SetupStep::Token;
    }

    /// Starts a new profile from the launch configuration.
    fn new_profile(&mut self) -> Result<(), String> {
        self.config = self.base_config.clone();
        // This computer, for the new profile.
        self.look_here();
        self.apply_connections()?;
        self.active_profile = None;
        self.profile_name_input.clear();
        // A new profile starts without another profile's pool.
        self.apply_saved_server(None);
        self.step = SetupStep::Hardware;
        Ok(())
    }

    fn save_sources(&mut self) -> Result<(), String> {
        if let Some(path) = self.sources_path.as_deref() {
            self.sources.save(path)?;
        }
        self.apply_connections()
    }

    /// Handles keyboard input for the active setup screen.
    fn handle_key(&mut self, key: KeyEvent) -> SetupAction {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return SetupAction::Cancel;
        }
        if let Some(field) = self.editing {
            self.handle_text_key(field, key);
            return SetupAction::Continue;
        }
        // Start uses what this computer offers for
        // the profile as it is now, so it waits a moment for a look still
        // under way.
        if self.presses_start(key.code) {
            if let Err(error) = self.take_looks_here(LOCAL_LOOK_WAIT) {
                self.status_line = error;
                return SetupAction::Continue;
            }
        }
        match self.step {
            SetupStep::Profiles => self.handle_profiles_key(key),
            SetupStep::Hardware => {
                match key.code {
                    KeyCode::Esc if !self.profiles.profiles.is_empty() => {
                        self.step = SetupStep::Profiles;
                    }
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('Q') => {
                        return SetupAction::Cancel
                    }
                    KeyCode::Up => {
                        self.mode = match self.mode {
                            MiningMode::Gpu => MiningMode::Pool,
                            MiningMode::Asic => MiningMode::Gpu,
                            MiningMode::Pool => MiningMode::Asic,
                        };
                    }
                    KeyCode::Down => {
                        self.mode = match self.mode {
                            MiningMode::Gpu => MiningMode::Asic,
                            MiningMode::Asic => MiningMode::Pool,
                            MiningMode::Pool => MiningMode::Gpu,
                        };
                    }
                    KeyCode::Enter => self.step = SetupStep::Network,
                    _ => {}
                }
                self.status_line.clear();
                SetupAction::Continue
            }
            SetupStep::Network => {
                match key.code {
                    KeyCode::Esc => self.step = SetupStep::Hardware,
                    KeyCode::Up | KeyCode::Down => {
                        self.toggle_network();
                        return SetupAction::Continue;
                    }
                    KeyCode::Enter => {
                        self.step = SetupStep::Token;
                        self.token_input.clear();
                        self.token_selected = 0;
                    }
                    _ => {}
                }
                self.status_line.clear();
                SetupAction::Continue
            }
            SetupStep::Token => self.handle_token_key(key),
            SetupStep::Settings => self.handle_settings_key(key),
            SetupStep::Connections => self.handle_connections_key(key),
            SetupStep::Gpus => self.handle_gpus_key(key),
            SetupStep::TailscalePeers => self.handle_tailscale_key(key),
        }
    }

    /// The GPU list: Space ticks or unticks a GPU, A ticks every GPU.
    fn handle_gpus_key(&mut self, key: KeyEvent) -> SetupAction {
        let count = self.devices.len();
        self.status_line.clear();
        match key.code {
            KeyCode::Up => self.selected = (self.selected + count - 1) % count,
            KeyCode::Down => self.selected = (self.selected + 1) % count,
            KeyCode::Char(' ') | KeyCode::Char('x') | KeyCode::Char('X') => {
                let tick = !self.chosen[self.selected];
                if !tick && self.chosen.iter().filter(|chosen| **chosen).count() == 1 {
                    self.status_line = "At least one GPU must mine.".into();
                } else {
                    self.chosen[self.selected] = tick;
                }
            }
            KeyCode::Char('a') | KeyCode::Char('A') => self.chosen = vec![true; count],
            KeyCode::Enter | KeyCode::Esc => self.open_settings(SettingsRow::Gpu),
            _ => {}
        }
        SetupAction::Continue
    }

    fn handle_profiles_key(&mut self, key: KeyEvent) -> SetupAction {
        let count = self.profiles.profiles.len();
        if self.profile_delete_pending {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    let mut updated = self.profiles.clone();
                    let result = updated.remove(self.profile_selected).and_then(|name| {
                        if let Some(path) = self.profile_path.as_deref() {
                            updated.save(path)?;
                            // Its kept choices go with it.
                            ProfileChoices::rename(path, &name, None)?;
                            self.saved_choices = ProfileChoices::load(path);
                        }
                        Ok(name)
                    });
                    match result {
                        Ok(name) => {
                            self.profiles = updated;
                            self.profile_selected =
                                self.profile_selected.min(self.profiles.profiles.len());
                            self.status_line = format!("Deleted profile \u{201c}{name}\u{201d}");
                        }
                        Err(error) => self.status_line = error,
                    }
                    self.profile_delete_pending = false;
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                    self.profile_delete_pending = false;
                    self.status_line.clear();
                }
                _ => {}
            }
            return SetupAction::Continue;
        }
        // Pickaxe's own update: U installs it, or restarts into an installed
        // one (no session runs here); X hides the notice.
        if let Some(press) = update_key(key.code, true) {
            match press {
                crate::update::Press::Restart => {
                    crate::update::request_restart();
                    return SetupAction::Cancel;
                }
                crate::update::Press::Said(text) => self.status_line = text,
            }
            return SetupAction::Continue;
        }
        match key.code {
            KeyCode::Esc => return SetupAction::Cancel,
            KeyCode::Up => self.profile_selected = (self.profile_selected + count) % (count + 1),
            KeyCode::Down => self.profile_selected = (self.profile_selected + 1) % (count + 1),
            KeyCode::Char('r') | KeyCode::Char('R') if self.profile_selected < count => {
                let name = self.profiles.profiles[self.profile_selected].name.clone();
                self.begin_edit(TextField::ProfileRename, name);
            }
            KeyCode::Char('d') | KeyCode::Char('D') | KeyCode::Delete
                if self.profile_selected < count =>
            {
                self.profile_delete_pending = true;
                self.status_line = format!(
                    "Delete profile \u{201c}{}\u{201d}? [Y] delete   [N] keep",
                    self.profiles.profiles[self.profile_selected].name
                );
            }
            KeyCode::Enter => {
                let result = if self.profile_selected < count {
                    self.open_profile(self.profile_selected)
                } else {
                    self.status_line.clear();
                    self.new_profile()
                };
                if let Err(error) = result {
                    self.status_line = error;
                }
            }
            _ => {}
        }
        SetupAction::Continue
    }

    fn handle_token_key(&mut self, key: KeyEvent) -> SetupAction {
        if self.mode == MiningMode::Pool {
            match key.code {
                KeyCode::Esc => self.step = SetupStep::Network,
                KeyCode::Up | KeyCode::Down => self.pool_target = 1 - self.pool_target,
                // An ASIC pool's mode first.
                KeyCode::Enter if self.pool_target == 0 => {
                    self.open_settings(SettingsRow::PoolMode)
                }
                KeyCode::Enter => self.open_settings(SettingsRow::Address),
                _ => {}
            }
            self.status_line.clear();
            return SetupAction::Continue;
        }
        if self.mode == MiningMode::Asic {
            match key.code {
                KeyCode::Esc => self.step = SetupStep::Network,
                KeyCode::Up | KeyCode::Down => self.asic_target = 1 - self.asic_target,
                KeyCode::Enter => self.open_settings(SettingsRow::AsicTarget),
                _ => {}
            }
            self.status_line.clear();
            return SetupAction::Continue;
        }
        match key.code {
            // Back to the open profile's settings, which sent
            // it here; a new profile goes back a step.
            KeyCode::Esc if self.active_profile.is_some() => {
                self.open_settings(SettingsRow::Token);
            }
            KeyCode::Esc => {
                self.step = SetupStep::Network;
                self.status_line.clear();
            }
            KeyCode::Enter
                if self.electric_listed()
                    && self.token_selected == self.matching_tokens().len() =>
            {
                self.electric = true;
                self.split = false;
                self.status_line.clear();
                self.open_settings(SettingsRow::Gpu);
            }
            // The hash split mines every GPU token; the runtime's
            // settings (donation, connections) follow its first token.
            KeyCode::Enter if self.split_listed() && self.token_selected == self.split_index() => {
                let first = crate::hash_split::SplitToken::available(self.config.network)
                    .into_iter()
                    .find_map(|token| match token {
                        crate::hash_split::SplitToken::Gpu(token) => Some(token),
                        crate::hash_split::SplitToken::Electric => None,
                    });
                if let Some(token) = first {
                    let _ = self.config.set_token(token.as_str());
                }
                self.electric = false;
                self.split = true;
                self.split_shares = Some(self.shares());
                self.status_line.clear();
                self.open_settings(SettingsRow::Gpu);
            }
            KeyCode::Enter => {
                self.electric = false;
                self.split = false;
                let matches = self.matching_tokens();
                let query = matches
                    .get(self.token_selected)
                    .map(|token| token.as_str())
                    .unwrap_or(self.token_input.as_str());
                match self
                    .config
                    .set_token(query)
                    .and_then(|()| self.config.token.ensure_supported(self.config.network))
                {
                    Ok(()) => {
                        self.status_line.clear();
                        self.open_settings(SettingsRow::Gpu);
                    }
                    Err(error) => self.status_line = error,
                }
            }
            KeyCode::Up | KeyCode::Down => {
                let count = self.matching_tokens().len()
                    + usize::from(self.electric_listed())
                    + usize::from(self.split_listed());
                if count > 0 {
                    self.token_selected = if key.code == KeyCode::Up {
                        (self.token_selected + count - 1) % count
                    } else {
                        (self.token_selected + 1) % count
                    };
                }
                self.status_line.clear();
            }
            KeyCode::Backspace => {
                self.token_input.pop();
                self.token_selected = 0;
                self.status_line.clear();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.token_input.push(ch);
                self.token_selected = 0;
                self.status_line.clear();
            }
            _ => {}
        }
        SetupAction::Continue
    }

    fn handle_settings_key(&mut self, key: KeyEvent) -> SetupAction {
        let rows = self.settings_rows();
        let row = self.current_row();
        self.status_line.clear();
        if self.pot_view {
            if matches!(
                key.code,
                KeyCode::Esc | KeyCode::Enter | KeyCode::Char('f' | 'F')
            ) {
                self.pot_view = false;
            }
            return SetupAction::Continue;
        }
        match key.code {
            KeyCode::Char('f' | 'F') if self.electric_in_use() => self.pot_view = true,
            // Esc first closes a share being edited, keeping its value.
            KeyCode::Esc if self.share_editing => self.share_editing = false,
            KeyCode::Esc => {
                if let Some(index) = self.active_profile {
                    self.step = SetupStep::Profiles;
                    self.profile_selected = index;
                } else {
                    self.step = SetupStep::Token;
                }
            }
            KeyCode::Up => {
                self.share_editing = false;
                self.settings_row = (self.settings_row + rows.len() - 1) % rows.len();
            }
            KeyCode::Down => {
                self.share_editing = false;
                self.settings_row = (self.settings_row + 1) % rows.len();
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char('+') | KeyCode::Char('-') => {
                let forward = matches!(key.code, KeyCode::Right | KeyCode::Char('+'));
                match row {
                    // An unopened donation row opens; the rate changes
                    // only once the miner sees it.
                    SettingsRow::Donation | SettingsRow::TokenDonation if !self.donation_shown => {
                        self.donation_shown = true;
                    }
                    SettingsRow::Network => self.toggle_network(),
                    // Left/Right moves a single choice to the next GPU; with
                    // several ticked, the list keeps them.
                    SettingsRow::Gpu
                        if self.chosen.iter().filter(|chosen| **chosen).count() == 1 =>
                    {
                        let count = self.devices.len();
                        let current = self.chosen.iter().position(|chosen| *chosen).unwrap_or(0);
                        let next = if forward {
                            (current + 1) % count
                        } else {
                            (current + count - 1) % count
                        };
                        let mut chosen = vec![false; count];
                        chosen[next] = true;
                        self.set_choice(chosen);
                    }
                    SettingsRow::Gpu => {
                        self.status_line =
                            "Several GPUs are ticked; press Enter to change them.".into();
                    }
                    SettingsRow::Intensity => {
                        let next = if forward {
                            self.config.intensity.saturating_add(10).min(100)
                        } else {
                            self.config.intensity.saturating_sub(10).max(10)
                        };
                        let _ = self.config.set_intensity(next);
                    }
                    SettingsRow::Share(_) if !self.share_editing => {
                        self.status_line = "Press Enter to change the split.".into();
                    }
                    // 5% steps, never past 100% in all.
                    SettingsRow::Share(index) => {
                        let mut shares = self.shares();
                        if let Err(error) = shares.step(usize::from(index), forward) {
                            self.status_line = error;
                        }
                        self.split_shares = Some(shares);
                        self.refresh_electric_pot();
                    }
                    SettingsRow::AsicTarget => self.asic_target = 1 - self.asic_target,
                    SettingsRow::Mining if self.mode == MiningMode::Gpu => {
                        self.gpu_join = !self.gpu_join;
                    }
                    SettingsRow::Mining => {
                        self.asic_mining = match self.asic_mining {
                            AsicMining::Solo => AsicMining::JoinPool,
                            AsicMining::JoinPool => AsicMining::Solo,
                        };
                    }
                    SettingsRow::PoolKind => {
                        self.pool_kind = match self.pool_kind {
                            PoolKind::Normal => PoolKind::P2PoolV2,
                            PoolKind::P2PoolV2 => PoolKind::Normal,
                        };
                    }
                    // The mode, and P2Pool's limits.
                    SettingsRow::PoolMode => self.pool_mode = self.pool_mode.step(forward),
                    SettingsRow::PoolFee
                        if forward
                            && self.pool_mode.p2pool()
                            && self.pool_target == 0
                            && u16::from(self.pool_fee.adjusted(true)) > P2POOL_MAX_BPS =>
                    {
                        self.status_line = "P2Pool takes a fee of at most 10%.".into();
                    }
                    SettingsRow::PoolFee => self.pool_fee = self.pool_fee.adjusted(forward),
                    SettingsRow::P2PoolDonation => {
                        let next = self.p2pool_donation().adjusted(forward);
                        if u16::from(next) > P2POOL_MAX_BPS {
                            self.status_line = "P2Pool's own donation is at most 10%.".into();
                        } else {
                            self.config.p2pool.donation =
                                (u16::from(next) != P2POOL_DONATION_DEFAULT_BPS).then_some(next);
                        }
                    }
                    SettingsRow::FeeFrom => {
                        use crate::donation::bch::FeeMode;
                        self.pool_fee_mode = match (self.pool_fee_mode, forward) {
                            (FeeMode::Coinbase, true) | (FeeMode::Both, false) => FeeMode::Work,
                            (FeeMode::Work, true) | (FeeMode::Coinbase, false) => FeeMode::Both,
                            (FeeMode::Both, true) | (FeeMode::Work, false) => FeeMode::Coinbase,
                        };
                    }
                    // The Advanced section.
                    SettingsRow::Advanced => self.toggle_advanced(),
                    SettingsRow::Donation => {
                        self.config.bch_donation = self
                            .config
                            .bch_donation
                            .adjusted(forward)
                            .at_least_minimum()
                    }
                    SettingsRow::StartDifficulty => {
                        self.start_difficulty = step_difficulty(self.start_difficulty, forward)
                    }
                    SettingsRow::Templates => self.toggle_templates(),
                    // Block notices from bitcoin.conf, or off.
                    SettingsRow::NodeZmq => {
                        self.node_zmq = if self.node_zmq.is_empty() {
                            "off".into()
                        } else {
                            String::new()
                        };
                    }
                    // P2Pool's templates: your own P2Pool node or not.
                    SettingsRow::JobDeclaration if self.pool_kind == PoolKind::P2PoolV2 => {
                        if self.own_p2pool {
                            self.own_p2pool = false;
                            self.job_declaration =
                                Some(crate::config::SavedDeclaration::FullRequired);
                        } else if self.job_declaration.is_some() {
                            self.job_declaration = None;
                        } else {
                            self.own_p2pool = true;
                        }
                    }
                    SettingsRow::JobDeclaration => self.cycle_job_declaration(forward),
                    SettingsRow::AcceptJd => self.cycle_accept_jd(forward),
                    // The token, and its donation in 0.5%
                    // steps, down to 0%.
                    SettingsRow::AsicToken => {
                        let count = (self.asic_tokens)(self.config.network).len().max(1);
                        self.asic_token = (self.asic_token.min(count - 1)
                            + if forward { 1 } else { count - 1 })
                            % count;
                    }
                    SettingsRow::TokenDonation => {
                        if let Some((_, donation, default)) = self.token_donation_terms() {
                            let mut next = donation.adjusted(forward);
                            if self.mode != MiningMode::Asic {
                                next = next.raised_to(default);
                            }
                            self.config.token_donation = Some(next);
                            if self.split {
                                for (token, _) in self.shares().iter() {
                                    self.config
                                        .token_donations
                                        .insert(token.name().into(), next);
                                }
                            } else if self.electric {
                                self.config.token_donations.insert("ELECTRIC".into(), next);
                            } else if self.mode == MiningMode::Gpu {
                                self.config
                                    .token_donations
                                    .insert(self.config.token.as_str().into(), next);
                            }
                        }
                    }
                    // A farm's rigs on and off; a pool always
                    // takes rigs.
                    SettingsRow::RigPort if self.mode == MiningMode::Gpu => {
                        self.rig_port = match self.rig_port {
                            Some(_) => None,
                            None => Some(DEFAULT_RIG_PORT),
                        };
                    }
                    SettingsRow::RigPort => {
                        self.status_line =
                            "A Public Solo Endpoint for GPU rigs always takes rigs; press Enter to \
                             change its port."
                                .into();
                    }
                    // The join adapter's SV2 door, on and off; it opens
                    // only on a port other than the SV1 port's.
                    SettingsRow::Sv2Port if self.joins_remote_pool() => {
                        if self.sv2_door {
                            self.sv2_door = false;
                        } else if self.sv2_port == self.sv1_port {
                            self.status_line =
                                "the SV1 and SV2 ports must differ; change one first.".into();
                        } else {
                            self.sv2_door = true;
                        }
                    }
                    SettingsRow::RigsOnly => self.rigs_only = !self.rigs_only,
                    SettingsRow::AutoUpdate => self.status_line = step_updates(forward),
                    _ => {}
                }
            }
            KeyCode::Enter => match row {
                SettingsRow::Network => self.toggle_network(),
                // The Advanced section.
                SettingsRow::Advanced => self.toggle_advanced(),
                SettingsRow::Templates => self.toggle_templates(),
                SettingsRow::NodeZmq => {
                    let value = self.node_zmq.clone();
                    self.begin_edit(TextField::NodeZmq, value);
                }
                SettingsRow::JobDeclaration if self.pool_kind == PoolKind::P2PoolV2 => {
                    if self.own_p2pool {
                        self.own_p2pool = false;
                        self.job_declaration = Some(crate::config::SavedDeclaration::FullRequired);
                    } else if self.job_declaration.is_some() {
                        self.job_declaration = None;
                    } else {
                        self.own_p2pool = true;
                    }
                }
                SettingsRow::JobDeclaration => self.cycle_job_declaration(true),
                SettingsRow::AcceptJd => self.cycle_accept_jd(true),
                SettingsRow::FallbackPools => {
                    let value = self.fallback_pools.join(" ");
                    self.begin_edit(TextField::FallbackPools, value);
                }
                // Your P2Pool peers and the node's P2P
                // address.
                SettingsRow::Peers => {
                    let value = self.p2pool_peers.join(" ");
                    self.begin_edit(TextField::Peers, value);
                }
                SettingsRow::NodeP2p => {
                    let value = self.config.p2pool.node_p2p.clone().unwrap_or_default();
                    self.begin_edit(TextField::NodeP2p, value);
                }
                // The rigs' port, rigs only, a rig's name.
                SettingsRow::RigPort => {
                    let value = self.rig_port.unwrap_or(DEFAULT_RIG_PORT).to_string();
                    self.begin_edit(TextField::RigPort, value);
                }
                SettingsRow::RigsOnly => self.rigs_only = !self.rigs_only,
                SettingsRow::AutoUpdate => self.status_line = step_updates(true),
                SettingsRow::RigName => {
                    let value = self.rig_name.clone();
                    self.begin_edit(TextField::RigName, value);
                }
                SettingsRow::StartDifficulty => {
                    let value = self
                        .start_difficulty
                        .map(|difficulty| difficulty.to_string())
                        .unwrap_or_default();
                    self.begin_edit(TextField::StartDifficulty, value);
                }
                SettingsRow::Sv1Port => {
                    let value = self.sv1_port.to_string();
                    self.begin_edit(TextField::Sv1Port, value);
                }
                SettingsRow::Sv2Port => {
                    let value = self.sv2_port.to_string();
                    self.begin_edit(TextField::Sv2Port, value);
                }
                SettingsRow::Backups => {
                    let value = self.backups.join(" ");
                    self.begin_edit(TextField::Backups, value);
                }
                SettingsRow::PoolUser => {
                    let value = self.pool_user.clone();
                    self.begin_edit(TextField::PoolUser, value);
                }
                SettingsRow::Address => {
                    let value = self.config.payout_address.clone();
                    self.begin_edit(TextField::Address, value);
                }
                SettingsRow::PoolAddress => {
                    let value = self.join_address.clone();
                    self.begin_edit(TextField::PoolAddress, value);
                }
                SettingsRow::PoolKey => {
                    let value = self.join_key.clone();
                    self.begin_edit(TextField::PoolKey, value);
                }
                SettingsRow::P2PoolApi => {
                    self.begin_edit(TextField::P2PoolApi, self.p2pool_prepare_api.clone())
                }
                SettingsRow::VerifyNode => {
                    self.begin_edit(TextField::VerifyNode, self.jd_verify_node.clone())
                }
                SettingsRow::P2PoolScreens => {
                    self.begin_edit(TextField::P2PoolScreens, self.p2pool_api.clone())
                }
                SettingsRow::FeeAddress => {
                    let value = self.pool_fee_address.clone();
                    self.begin_edit(TextField::FeeAddress, value);
                }
                SettingsRow::PoolName => {
                    let value = self.pool_tag.clone();
                    self.begin_edit(TextField::PoolName, value);
                }
                SettingsRow::Mining
                | SettingsRow::PoolKind
                | SettingsRow::PoolMode
                | SettingsRow::PoolFee
                | SettingsRow::FeeFrom
                | SettingsRow::P2PoolDonation
                | SettingsRow::AsicToken => {
                    self.status_line = "Use Left/Right to change this row.".into();
                }
                SettingsRow::Donation | SettingsRow::TokenDonation => {
                    self.donation_shown = !self.donation_shown;
                }
                SettingsRow::ProfileName => {
                    let value = self.profile_name_input.clone();
                    self.begin_edit(TextField::ProfileName, value);
                }
                SettingsRow::Fulcrum | SettingsRow::Node => {
                    self.connection_kind = if row == SettingsRow::Fulcrum {
                        ConnectionKind::Fulcrum
                    } else {
                        ConnectionKind::Node
                    };
                    self.connection_selected = 0;
                    self.step = SetupStep::Connections;
                    if row == SettingsRow::Node {
                        self.check_local_node();
                    } else {
                        // A Fulcrum server on this computer.
                        self.find_here_start();
                    }
                }
                // Joining a GPU pool or farm needs its coordinator and key,
                // and the payout a public pool claims this rig's wins to.
                SettingsRow::Start if self.mode == MiningMode::Gpu && self.gpu_join => {
                    if !self.join_address.contains(':') {
                        self.status_line =
                            "Enter the coordinator's address as HOST:PORT (its Connection info shows it)."
                                .into();
                        self.open_settings(SettingsRow::PoolAddress);
                    } else if self.join_key.trim().is_empty() {
                        self.status_line = "Enter the coordinator's key.".into();
                        self.open_settings(SettingsRow::PoolKey);
                    } else if crate::config::validate_payout_address(
                        self.config.network,
                        &self.config.payout_address,
                    )
                    .is_err()
                    {
                        self.status_line =
                            "Enter your payout address (a q address): a public pool claims your wins to it."
                                .into();
                        self.open_settings(SettingsRow::Address);
                    } else if self.chosen_gpus().is_empty() {
                        self.status_line = "Choose at least one GPU.".into();
                        self.open_settings(SettingsRow::Gpu);
                    } else {
                        return SetupAction::Complete;
                    }
                }
                // A token instead of BCH needs one registered
                // and a payout address for its wins, never a node.
                SettingsRow::Start if self.mode == MiningMode::Asic && self.asic_target == 1 => {
                    if self.chosen_asic_token().is_none() {
                        self.status_line = format!(
                            "No ASIC-exclusive token is deployed on {} yet; choose BCH.",
                            network_label(self.config.network)
                        );
                    } else if crate::config::validate_payout_address(
                        self.config.network,
                        &self.config.payout_address,
                    )
                    .is_err()
                    {
                        self.status_line =
                            "Enter a BCH payout address for the selected network: the token's wins go to it."
                                .into();
                        self.open_settings(SettingsRow::Address);
                    } else {
                        return SetupAction::Complete;
                    }
                }
                // P2Pool pays shares to the payout's key (its
                // share address), and your own P2Pool node takes its
                // templates and block notices from your node.
                SettingsRow::Start
                    if self.mode == MiningMode::Asic
                        && self.asic_mining == AsicMining::JoinPool
                        && self.pool_kind == PoolKind::P2PoolV2 =>
                {
                    let payout = self.config.payout_address.trim();
                    if crate::config::validate_payout_address(self.config.network, payout).is_err()
                        || crate::tx::p2pool_share_address(payout).is_err()
                    {
                        self.status_line = format!(
                            "P2Pool pays shares to a key: enter a {}q… payout address for this network.",
                            match self.config.network {
                                MiningNetwork::Mainnet => "bitcoincash:",
                                MiningNetwork::Chipnet => "bchtest:",
                            }
                        );
                        self.open_settings(SettingsRow::Address);
                    } else if !self.own_p2pool && !self.join_address.contains(':') {
                        self.status_line = "Enter the P2Pool node's address as HOST:PORT.".into();
                        self.open_settings(SettingsRow::PoolAddress);
                    } else if !self.own_p2pool && self.join_key.trim().is_empty() {
                        self.status_line =
                            "Enter the P2Pool node's authority key, as it publishes it.".into();
                        self.open_settings(SettingsRow::PoolKey);
                    } else if (self.own_p2pool || self.job_declaration.is_some())
                        && self.config.custom_node_endpoints().is_empty()
                    {
                        self.connection_kind = ConnectionKind::Node;
                        self.connection_selected = self
                            .sources
                            .list(self.config.network, ConnectionKind::Node)
                            .len();
                        self.step = SetupStep::Connections;
                        self.check_local_node();
                        self.status_line = if self.own_p2pool {
                            "Your own P2Pool node takes its templates from your own BCH node: add it here."
                        } else {
                            "Your templates at public P2Pool require your own BCH node: add it here."
                        }
                        .into();
                    } else if !self.own_p2pool
                        && self.job_declaration.is_some()
                        && crate::config::validate_p2pool_preparation_url(&self.p2pool_prepare_api)
                            .is_err()
                    {
                        self.status_line = "Enter the P2Pool node's preparation URL; its version must support /jd_prepare.".into();
                        self.open_settings(SettingsRow::P2PoolApi);
                    } else if self.own_p2pool && !self.p2pool_hears_blocks() {
                        // Or its P2P address (Knuth).
                        self.open_node_p2p();
                    } else {
                        return SetupAction::Complete;
                    }
                }
                // Joining a pool needs the pool.
                SettingsRow::Start
                    if self.mode == MiningMode::Asic
                        && self.asic_mining == AsicMining::JoinPool =>
                {
                    if !self.join_address.contains(':') {
                        self.status_line = "Enter the pool's address as HOST:PORT.".into();
                        self.open_settings(SettingsRow::PoolAddress);
                    } else if self.join_key.trim().is_empty() {
                        self.status_line =
                            "Enter the pool's authority key, as it publishes it.".into();
                        self.open_settings(SettingsRow::PoolKey);
                    } else if self.config.payout_address.trim().is_empty() {
                        self.status_line =
                            "Enter your payout address: the pool knows you by it.".into();
                        self.open_settings(SettingsRow::Address);
                    } else if self.job_declaration.is_some()
                        && crate::config::validate_payout_address(
                            self.config.network,
                            &self.config.payout_address,
                        )
                        .is_err()
                    {
                        // Your own templates pay your payout
                        // address at the pool, and come from your node.
                        self.status_line =
                            "Enter a BCH payout address for the selected network: the pool pays your blocks there."
                                .into();
                        self.open_settings(SettingsRow::Address);
                    } else if self.job_declaration.is_some() && !self.pool_user.trim().is_empty() {
                        self.status_line =
                            "With your own templates the pool knows you by your payout address; clear the pool username."
                                .into();
                        self.open_settings(SettingsRow::PoolUser);
                    } else if self.job_declaration.is_some()
                        && self.config.custom_node_endpoints().is_empty()
                    {
                        self.connection_kind = ConnectionKind::Node;
                        self.connection_selected = self
                            .sources
                            .list(self.config.network, ConnectionKind::Node)
                            .len();
                        self.step = SetupStep::Connections;
                        self.check_local_node();
                        self.status_line =
                            "Your own templates come from your own BCH node: add it here.".into();
                    } else {
                        return SetupAction::Complete;
                    }
                }
                // Running a pool needs a payout and a valid fee address, and
                // an ASIC pool the miner's own node.
                // And the P2Pool limit on the fee; P2Pool fits the pool
                // name itself.
                SettingsRow::Start if self.mode == MiningMode::Pool => {
                    let p2pool = self.pool_target == 0 && self.pool_mode.p2pool();
                    if self.pool_target != 0 {
                        // A GPU pool pays token claims, which
                        // go to q addresses only.
                        if crate::config::validate_payout_address(
                            self.config.network,
                            &self.config.payout_address,
                        )
                        .is_err()
                        {
                            self.status_line =
                                "Enter your payout address (a q address) for the selected network."
                                    .into();
                            self.open_settings(SettingsRow::Address);
                        } else if !self.pool_fee_address.trim().is_empty()
                            && crate::config::validate_payout_address(
                                self.config.network,
                                &self.pool_fee_address,
                            )
                            .is_err()
                        {
                            self.status_line =
                                "The fee address for GPU rigs must be a q address on this network: token claims pay q addresses."
                                    .into();
                            self.open_settings(SettingsRow::FeeAddress);
                        } else {
                            return SetupAction::Complete;
                        }
                    } else if crate::config::validate_payout_address(
                        self.config.network,
                        &self.config.payout_address,
                    )
                    .is_err()
                    {
                        self.status_line =
                            "Enter your BCH payout address for the selected network.".into();
                        self.open_settings(SettingsRow::Address);
                    } else if !self.pool_fee_address.trim().is_empty()
                        && crate::config::validate_coinbase_address(
                            self.config.network,
                            &self.pool_fee_address,
                        )
                        .is_err()
                    {
                        self.status_line =
                            "The fee address must be a q or p address on this network.".into();
                        self.open_settings(SettingsRow::FeeAddress);
                    } else if p2pool && u16::from(self.pool_fee) > P2POOL_MAX_BPS {
                        self.status_line =
                            "P2Pool takes a fee of at most 10%, from the coinbase; lower the fee."
                                .into();
                        self.open_settings(SettingsRow::PoolFee);
                    } else if self.config.custom_node_endpoints().is_empty() {
                        self.connection_kind = ConnectionKind::Node;
                        self.connection_selected = self
                            .sources
                            .list(self.config.network, ConnectionKind::Node)
                            .len();
                        self.step = SetupStep::Connections;
                        self.check_local_node();
                        self.status_line = if p2pool {
                            "P2Pool takes its templates from your own BCH node: add it here."
                        } else {
                            "A Public Solo Endpoint builds blocks from your own BCH node: add it here."
                        }
                        .into();
                    } else if p2pool && !self.p2pool_hears_blocks() {
                        self.open_node_p2p();
                    } else {
                        return SetupAction::Complete;
                    }
                }
                // ASIC mode starts the BCH ASIC server: blocks come from the
                // miner's own BCH node and pay the payout address directly.
                SettingsRow::Start if self.mode == MiningMode::Asic => {
                    if self.config.payout_address.trim().is_empty() {
                        self.status_line = "Enter a payout address first.".into();
                        self.open_settings(SettingsRow::Address);
                    } else if crate::config::validate_payout_address(
                        self.config.network,
                        &self.config.payout_address,
                    )
                    .is_err()
                    {
                        self.status_line =
                            "Enter a BCH payout address for the selected network.".into();
                        self.open_settings(SettingsRow::Address);
                    } else if self.config.custom_node_endpoints().is_empty() {
                        // Straight to the BCH node list, which looks for a
                        // node on this computer.
                        self.connection_kind = ConnectionKind::Node;
                        self.connection_selected = self
                            .sources
                            .list(self.config.network, ConnectionKind::Node)
                            .len();
                        self.step = SetupStep::Connections;
                        self.check_local_node();
                        self.status_line =
                            "BCH ASIC mining builds blocks from your own BCH node: add it here."
                                .into();
                    } else {
                        return SetupAction::Complete;
                    }
                }
                SettingsRow::Start if self.config.payout_address.trim().is_empty() => {
                    self.status_line = "Enter a payout address first.".into();
                    self.open_settings(SettingsRow::Address);
                }
                // A split starts with a token mining.
                SettingsRow::Start if self.split && self.shares().validate().is_err() => {
                    self.status_line = self.shares().validate().unwrap_err();
                }
                SettingsRow::Start
                    if self.split
                        && self.shares().iter().any(|(token, share)| {
                            share > 0 && token != crate::hash_split::SplitToken::Electric
                        })
                        && self.config.ensure_mining_supported().is_err() =>
                {
                    self.status_line = self.config.ensure_mining_supported().unwrap_err();
                }
                // ELECTRIC (alone or in a split) checks its pot's
                // balance before mining starts.
                SettingsRow::Start if self.electric_in_use() => match &self.electric_pot {
                    Some((made_for, Ok(_))) => {
                        let made_for = made_for.clone();
                        return self.start_after_pot_check(made_for);
                    }
                    Some((_, Err(error))) => self.status_line = error.clone(),
                    None => self.status_line = "Enter a payout address first.".into(),
                },
                SettingsRow::Start if self.split => return SetupAction::Complete,
                SettingsRow::Start => match self.config.ensure_mining_supported() {
                    Ok(()) => return SetupAction::Complete,
                    Err(error) => self.status_line = error,
                },
                SettingsRow::Gpu => self.step = SetupStep::Gpus,
                SettingsRow::Token => self.open_token_list(),
                SettingsRow::Share(_) => {
                    self.share_editing = !self.share_editing;
                    if self.share_editing {
                        self.status_line =
                            "Left/Right changes this share in 5% steps; Enter keeps it.".into();
                    }
                }
                SettingsRow::Intensity | SettingsRow::AsicTarget => {
                    self.status_line = "Use Left/Right to change this row.".into();
                }
            },
            _ => {}
        }
        SetupAction::Continue
    }

    fn handle_connections_key(&mut self, key: KeyEvent) -> SetupAction {
        let network = self.config.network;
        let count = self.sources.list(network, self.connection_kind).len();
        // The node found on this computer is one more row, after "+ add".
        let offer = self.local_node_offer().is_some();
        // Then what the searches found.
        let found: Vec<String> = self
            .found_offers()
            .iter()
            .map(|(_, found)| found.url().to_owned())
            .collect();
        let first_found = count + 1 + usize::from(offer);
        let rows = first_found + found.len();
        self.connection_selected = self.connection_selected.min(rows - 1);
        self.status_line.clear();
        // A public address waits for [Y] until the next key.
        let question = self.public_question.take();
        match key.code {
            KeyCode::Esc => {
                let row = match self.connection_kind {
                    ConnectionKind::Fulcrum => SettingsRow::Fulcrum,
                    ConnectionKind::Node => SettingsRow::Node,
                };
                self.open_settings(row);
            }
            KeyCode::Up => self.connection_selected = (self.connection_selected + rows - 1) % rows,
            KeyCode::Down => self.connection_selected = (self.connection_selected + 1) % rows,
            KeyCode::Enter if offer && self.connection_selected == count + 1 => {
                self.add_local_node()
            }
            // Something a search found.
            KeyCode::Enter if self.connection_selected >= first_found => {
                self.add_found(found[self.connection_selected - first_found].clone())
            }
            KeyCode::Enter => {
                let value = self
                    .sources
                    .list(network, self.connection_kind)
                    .get(self.connection_selected)
                    .cloned()
                    .unwrap_or_default();
                self.begin_edit(TextField::Connection, value);
            }
            KeyCode::Delete | KeyCode::Char('d') | KeyCode::Char('D')
                if self.connection_selected < count =>
            {
                self.sources
                    .remove(network, self.connection_kind, self.connection_selected);
                self.status_line = match self.save_sources() {
                    Ok(()) => format!("Removed from every profile on {}.", network_label(network)),
                    Err(error) => error,
                };
                self.connection_selected = self.connection_selected.min(count - 1);
            }
            // Yes to a public address, another computer, a
            // Tailscale computer, and the selected node's cookie file.
            KeyCode::Char('y') | KeyCode::Char('Y') if question.is_some() => {
                if let Some((label, host)) = question {
                    self.find_there_start(label, host, true);
                }
            }
            KeyCode::Char('f') | KeyCode::Char('F') => {
                self.begin_edit(TextField::Computer, String::new())
            }
            KeyCode::Char('t') | KeyCode::Char('T') => self.open_tailscale(),
            KeyCode::Char('c') | KeyCode::Char('C')
                if self.connection_kind == ConnectionKind::Node =>
            {
                let start = match (&self.cookies, self.selected_node_endpoint()) {
                    (Err(error), _) => Err(format!(
                        "The saved cookie files cannot be read ({error}); fix or delete that file first."
                    )),
                    (Ok(_), None) => {
                        Err("Choose a saved node, then press C for its cookie file.".to_owned())
                    }
                    (Ok(cookies), Some((host, port))) => Ok(cookies
                        .get(&host, port)
                        .map(|path| path.display().to_string())
                        .unwrap_or_default()),
                };
                match start {
                    Ok(value) => self.begin_edit(TextField::CookieFile, value),
                    Err(message) => self.status_line = message,
                }
            }
            _ => {}
        }
        SetupAction::Continue
    }

    fn handle_text_key(&mut self, field: TextField, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => {
                self.editing = None;
                self.status_line.clear();
            }
            KeyCode::Backspace => {
                self.text_input.pop();
                self.status_line.clear();
            }
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.text_input.push(ch);
                self.status_line.clear();
            }
            KeyCode::Enter => match self.commit_text(field) {
                Ok(message) => {
                    self.editing = None;
                    self.status_line = message;
                }
                Err(error) => self.status_line = error,
            },
            _ => {}
        }
    }

    /// Saves the typed value; on error the field stays open.
    fn commit_text(&mut self, field: TextField) -> Result<String, String> {
        let value = self.text_input.trim().to_string();
        match field {
            TextField::ProfileRename => {
                let mut updated = self.profiles.clone();
                let old = updated.profiles[self.profile_selected].name.clone();
                updated.rename(self.profile_selected, &value)?;
                if let Some(path) = self.profile_path.as_deref() {
                    updated.save(path)?;
                    // Its kept choices follow the new name.
                    let new = updated.profiles[self.profile_selected].name.clone();
                    ProfileChoices::rename(path, &old, Some(&new))?;
                    self.saved_choices = ProfileChoices::load(path);
                    // The profile last started keeps its place under its new
                    // name.
                    if last_profile(path).is_some_and(|last| last.eq_ignore_ascii_case(&old)) {
                        save_last_profile(path, &new)?;
                    }
                }
                self.profiles = updated;
                Ok("Profile renamed".into())
            }
            TextField::Address => {
                self.config.set_payout(value)?;
                Ok(String::new())
            }
            TextField::ProfileName => {
                self.profile_name_input = value;
                Ok(String::new())
            }
            // The pool's address, or the one line SV2 pools publish with
            // their key (stratum2+tcp://HOST:PORT/KEY), which fills the key.
            TextField::PoolAddress => {
                if value.is_empty() {
                    self.join_address = value;
                    return Ok(String::new());
                }
                let (address, key) = crate::stratum_v2::split_pool_address(&value)?;
                self.join_address = address;
                Ok(match key {
                    Some(key) => {
                        self.join_key = key;
                        "The pool's key came with its address.".into()
                    }
                    None => String::new(),
                })
            }
            TextField::PoolKey => {
                self.join_key = value;
                Ok(String::new())
            }
            TextField::P2PoolApi => {
                crate::config::validate_p2pool_preparation_url(&value)?;
                self.p2pool_prepare_api = value;
                Ok(String::new())
            }
            // Empty clears it: no second node checks the payouts.
            TextField::VerifyNode => {
                if !value.is_empty() {
                    crate::config::validate_verify_node(&value)?;
                }
                self.jd_verify_node = value;
                Ok(String::new())
            }
            // Empty clears it: the API is looked for on the node's host.
            TextField::P2PoolScreens => {
                self.p2pool_api = if value.is_empty() {
                    value
                } else {
                    crate::config::p2pool_api_base(&value)?
                };
                Ok(String::new())
            }
            TextField::FeeAddress => {
                if !value.is_empty() {
                    crate::config::validate_coinbase_address(self.config.network, &value)
                        .map_err(|_| "enter a q or p address on this network")?;
                }
                self.pool_fee_address = value;
                Ok(String::new())
            }
            TextField::PoolName => {
                // Never refused. P2Pool fits its own pool signature; the name
                // of this server is kept as it will be written.
                if self.mode == MiningMode::Pool && self.pool_mode.p2pool() {
                    self.pool_tag = value;
                    return Ok(String::new());
                }
                let fitted = crate::config::fit_pool_tag(&value);
                self.pool_tag = fitted.tag;
                Ok(fitted
                    .change
                    .map(|change| format!("Pool name: {change}."))
                    .unwrap_or_default())
            }
            // Your P2Pool peers and the node's P2P address
            // (empty: the usual one).
            TextField::Peers => {
                self.p2pool_peers = parse_p2pool_peers(&value)?;
                Ok(String::new())
            }
            TextField::NodeP2p => {
                self.config.p2pool.node_p2p = if value.is_empty() {
                    None
                } else {
                    Some(crate::config::validate_node_p2p(&value).map_err(|_| {
                        "give the node's P2P address as HOST:PORT, such as 192.168.1.5:8333"
                            .to_owned()
                    })?)
                };
                Ok(String::new())
            }
            // The Advanced section's text rows.
            TextField::StartDifficulty => {
                let digits: String = value.chars().filter(|c| *c != ',' && *c != '_').collect();
                self.start_difficulty = if digits.is_empty() {
                    None
                } else {
                    match digits.parse::<u64>() {
                        Ok(difficulty) if (1..=MAX_START_DIFFICULTY).contains(&difficulty) => {
                            Some(difficulty).filter(|d| *d != DEFAULT_START_DIFFICULTY)
                        }
                        _ => return Err("use a start difficulty from 1 to 2^48".into()),
                    }
                };
                Ok(String::new())
            }
            TextField::Sv1Port | TextField::Sv2Port => {
                let port = value
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or("use a port from 1 to 65535")?;
                let other = if field == TextField::Sv1Port {
                    self.sv2_port
                } else {
                    self.sv1_port
                };
                // A pool join with its door closed binds no SV2 listener,
                // so only an open door needs the ports to differ.
                if port == other && (!self.joins_remote_pool() || self.sv2_door) {
                    return Err("the SV1 and SV2 ports must differ".into());
                }
                if Some(port) == self.template_port {
                    return Err("that port serves templates; turn that off first".into());
                }
                if field == TextField::Sv1Port {
                    self.sv1_port = port;
                } else {
                    self.sv2_port = port;
                }
                Ok(String::new())
            }
            TextField::Backups => {
                // A GPU rig's backups are coordinators.
                let what = if self.mode == MiningMode::Gpu {
                    "backup coordinator"
                } else {
                    "backup pool"
                };
                self.backups = pool_list(&value, what)?;
                Ok(String::new())
            }
            // The rigs' port (empty: none for a farm, 3340 for
            // a pool) and a rig's name (empty: the computer's).
            TextField::RigPort => {
                if value.is_empty() {
                    self.rig_port = None;
                    return Ok(String::new());
                }
                let port = value
                    .parse::<u16>()
                    .ok()
                    .filter(|port| *port != 0)
                    .ok_or("use a port from 1 to 65535")?;
                self.rig_port = Some(port);
                Ok(String::new())
            }
            TextField::RigName => {
                if value.chars().count() > 64 || value.chars().any(char::is_control) {
                    return Err("use up to 64 printable characters".into());
                }
                self.rig_name = value;
                Ok(String::new())
            }
            // Solo mining's fallback pools.
            TextField::FallbackPools => {
                self.fallback_pools = pool_list(&value, "fallback pool")?;
                Ok(String::new())
            }
            TextField::PoolUser => {
                if value.len() > 255 || value.chars().any(char::is_control) {
                    return Err("use up to 255 printable characters".into());
                }
                self.pool_user = value;
                Ok(String::new())
            }
            // The node's ZMQ block notices.
            TextField::NodeZmq => {
                self.node_zmq = match crate::config::parse_node_zmq(&value)? {
                    crate::config::NodeZmq::Auto => String::new(),
                    crate::config::NodeZmq::Off => "off".into(),
                    crate::config::NodeZmq::At(url) => url,
                };
                Ok(String::new())
            }
            // Another computer, searched on a thread.
            TextField::Computer => {
                if !value.is_empty() {
                    self.find_there_start(value.clone(), value, false);
                }
                Ok(String::new())
            }
            // The selected node's cookie file; empty removes it.
            TextField::CookieFile => {
                let (host, port) = self
                    .selected_node_endpoint()
                    .ok_or("choose a saved node first")?;
                let mut cookies = self.cookies.clone()?;
                let path = value.trim_matches('"').trim();
                if path.is_empty() {
                    cookies.remove(&host, port);
                } else {
                    cookies.put(&host, port, std::path::Path::new(path))?;
                }
                if let Some(saved) = self.cookies_path.as_deref() {
                    cookies.save(saved)?;
                }
                (self.apply_cookies)(cookies.entries());
                self.cookies = Ok(cookies);
                self.check_saved_nodes();
                Ok(if path.is_empty() {
                    format!("{host}:{port} no longer logs in with a saved cookie file.")
                } else {
                    format!("Pickaxe logs in to {host}:{port} with that cookie file.")
                })
            }
            TextField::Connection => {
                let network = self.config.network;
                let index = self.connection_selected;
                if value.is_empty() {
                    self.sources.remove(network, self.connection_kind, index);
                } else {
                    let mut updated = self.sources.clone();
                    updated.put(network, self.connection_kind, Some(index), &value)?;
                    self.sources = updated;
                }
                self.save_sources()?;
                // The saved nodes are checked again.
                if self.connection_kind == ConnectionKind::Node {
                    self.check_saved_nodes();
                }
                Ok(format!(
                    "Saved for every profile on {}.",
                    network_label(network)
                ))
            }
        }
    }
}

fn network_label(network: MiningNetwork) -> &'static str {
    match network {
        MiningNetwork::Mainnet => "Mainnet",
        MiningNetwork::Chipnet => "Chipnet",
    }
}

pub(crate) struct TerminalSession {
    pub(crate) terminal: PickaxeTerminal,
}

impl TerminalSession {
    /// Enters raw terminal mode and switches to the alternate screen.
    pub(crate) fn enter() -> Result<Self, String> {
        enable_raw_mode().map_err(|error| format!("enable terminal raw mode: {error}"))?;
        let mut stdout = io::stdout();
        if let Err(error) = execute!(stdout, EnterAlternateScreen) {
            let _ = disable_raw_mode();
            return Err(format!("enter alternate terminal screen: {error}"));
        }
        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(mut terminal) => {
                if let Err(error) = terminal.clear() {
                    let _ = disable_raw_mode();
                    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen);
                    let _ = terminal.show_cursor();
                    return Err(format!("clear terminal: {error}"));
                }
                Ok(Self { terminal })
            }
            Err(error) => {
                let _ = disable_raw_mode();
                let mut stdout = io::stdout();
                let _ = execute!(stdout, LeaveAlternateScreen);
                Err(format!("initialize terminal: {error}"))
            }
        }
    }
}

impl Drop for TerminalSession {
    /// Releases resources owned by TerminalSession.
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen);
        let _ = self.terminal.show_cursor();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PaletteCommand {
    SetIntensity(u8),
    Pause,
    Resume,
    Reconnect,
    SetPayout(String),
    SetEndpoint(Option<String>),
    Status,
    Config,
    Logs,
    Devices,
    Backend,
    Benchmark,
    Charts(ChartRequest),
    /// The hash split's shares, rates and GPUs.
    Split,
    /// ELECTRIC's rate, rewards, fee pot and state.
    Electric,
    /// The fee pot's address and QR code.
    Pot,
    Help,
    Quit,
}

/// A live value the optional history charts can plot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChartMetric {
    Hashrate,
    Temperature,
    Power,
    Fan,
    Utilization,
    CoreClock,
}

impl ChartMetric {
    const ALL: [Self; 6] = [
        Self::Hashrate,
        Self::Temperature,
        Self::Power,
        Self::Fan,
        Self::Utilization,
        Self::CoreClock,
    ];

    /// Accepts the command names shown in help, plus a few aliases.
    fn parse(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "hash" | "hashrate" | "rate" => Some(Self::Hashrate),
            "temp" | "temperature" => Some(Self::Temperature),
            "power" | "watts" => Some(Self::Power),
            "fan" => Some(Self::Fan),
            "util" | "utilization" | "load" => Some(Self::Utilization),
            "clock" | "clocks" | "core" => Some(Self::CoreClock),
            _ => None,
        }
    }

    /// Short command name.
    fn name(self) -> &'static str {
        match self {
            Self::Hashrate => "hash",
            Self::Temperature => "temp",
            Self::Power => "power",
            Self::Fan => "fan",
            Self::Utilization => "util",
            Self::CoreClock => "clock",
        }
    }

    /// Chart title.
    fn title(self) -> &'static str {
        match self {
            Self::Hashrate => "Hashrate",
            Self::Temperature => "GPU temperature",
            Self::Power => "GPU power",
            Self::Fan => "Fan speed",
            Self::Utilization => "GPU utilization",
            Self::CoreClock => "Core clock",
        }
    }

    /// Reads this metric from one history sample.
    fn value(self, sample: &HistorySample) -> Option<f64> {
        let gpu = &sample.gpu;
        match self {
            Self::Hashrate => Some(sample.rate),
            Self::Temperature => gpu.temperature_c,
            Self::Power => gpu.power_watts,
            Self::Fan => gpu.fan_percent,
            Self::Utilization => gpu.gpu_utilization_percent,
            Self::CoreClock => gpu.graphics_clock_mhz,
        }
        .filter(|value| value.is_finite())
    }

    /// Formats a value of this metric for titles and axis labels.
    fn format(self, value: f64) -> String {
        match self {
            Self::Hashrate => crate::telemetry::format_hash_rate(value),
            Self::Temperature => format!("{value:.0} C"),
            Self::Power => format!("{value:.0} W"),
            Self::Fan | Self::Utilization => format!("{value:.0}%"),
            Self::CoreClock => format!("{value:.0} MHz"),
        }
    }

    /// Axis top: 100 for percentages and temperature unless exceeded,
    /// otherwise a round number above the largest value.
    fn axis_top(self, largest: f64) -> f64 {
        match self {
            Self::Fan | Self::Utilization => 100.0,
            Self::Temperature => nice_ceiling(largest * 1.1).max(100.0),
            _ => nice_ceiling(largest * 1.1),
        }
    }
}

/// One history point for the charts.
#[derive(Debug, Clone, Default)]
struct HistorySample {
    rate: f64,
    gpu: crate::telemetry::GpuTelemetry,
    /// Each token's rate in a hash split, in the split's order.
    tokens: Vec<f64>,
}

/// A `/chart` request or chart key.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChartRequest {
    /// `G`: show or hide the chosen charts.
    Toggle,
    On,
    Off,
    /// Show exactly these charts.
    Show(Vec<ChartMetric>),
    Add(Vec<ChartMetric>),
    Remove(Vec<ChartMetric>),
    /// `/chart options`: open the chart options menu.
    Options,
}

/// Charts shown the first time `G` is pressed.
const DEFAULT_CHARTS: [ChartMetric; 2] = [ChartMetric::Hashrate, ChartMetric::Temperature];

/// Puts charts in the fixed on-screen order and drops duplicates.
fn chart_order(metrics: &[ChartMetric]) -> Vec<ChartMetric> {
    ChartMetric::ALL
        .into_iter()
        .filter(|metric| metrics.contains(metric))
        .collect()
}

struct TuiState {
    command_mode: bool,
    command_input: String,
    command_history: VecDeque<String>,
    command_history_cursor: Option<usize>,
    command_draft: String,
    show_help: bool,
    settings_mode: bool,
    /// Advanced settings (`a`), where the donation is set.
    advanced_mode: bool,
    /// The donation line in Advanced settings, opened with `d`; hidden
    /// each time Advanced opens (`SetupFlow::donation_shown`'s rule).
    donation_shown: bool,
    profiles_requested: bool,
    profile_idle_since: Option<Instant>,
    profile_was_paused: bool,
    logs_mode: bool,
    /// Connection info (`i`): the command each rig runs, one per
    /// address, found when the page opens.
    connect: Option<Vec<(crate::reach::Place, String)>>,
    status_line: String,
    events: VecDeque<String>,
    devices: Vec<GpuDevice>,
    history: VecDeque<HistorySample>,
    last_history_sample: Option<Instant>,
    /// Charts on screen; empty means charts are hidden (the default).
    charts: Vec<ChartMetric>,
    /// The charts `G` shows; hash rate and temperature at first.
    chart_selection: Vec<ChartMetric>,
    /// Cursor row while the chart options menu is open.
    chart_options: Option<usize>,
    /// A hash split's tokens or ELECTRIC's session; `None`
    /// while PHOTON mines alone.
    tokens: Option<Tokens>,
}

impl TuiState {
    fn request_profiles(&mut self, was_paused: bool) {
        self.profiles_requested = true;
        self.profile_was_paused = was_paused;
        self.profile_idle_since = None;
        self.status_line =
            "Finishing pending rewards before profiles; Esc keeps this session.".into();
    }

    fn profiles_ready(&mut self, pending: bool, now: Instant) -> bool {
        if !self.profiles_requested {
            return false;
        }
        if pending {
            self.profile_idle_since = None;
            return false;
        }
        now.duration_since(*self.profile_idle_since.get_or_insert(now))
            >= Duration::from_millis(500)
    }
    /// Creates a TuiState for the terminal interface.
    fn new(_snapshot: &RuntimeSnapshot) -> Self {
        Self::starting("started; supervising PHOTON state".into())
    }

    /// A TuiState whose event log opens with `first`.
    fn starting(first: String) -> Self {
        let mut events = VecDeque::with_capacity(EVENT_HISTORY_CAP);
        events.push_back(first);
        Self {
            command_mode: false,
            command_input: String::new(),
            command_history: VecDeque::with_capacity(COMMAND_HISTORY_CAP),
            command_history_cursor: None,
            command_draft: String::new(),
            show_help: false,
            settings_mode: false,
            advanced_mode: false,
            donation_shown: false,
            profiles_requested: false,
            profile_idle_since: None,
            profile_was_paused: false,
            logs_mode: false,
            connect: None,
            status_line: String::new(),
            events,
            devices: Vec::new(),
            history: VecDeque::with_capacity(HISTORY_CAP),
            last_history_sample: None,
            charts: Vec::new(),
            chart_selection: DEFAULT_CHARTS.to_vec(),
            chart_options: None,
            tokens: None,
        }
    }

    /// Records hash rate and GPU telemetry for the charts at most once per
    /// sample interval, whether or not charts are shown.
    fn record_sample(&mut self, snapshot: &RuntimeSnapshot, now: Instant) {
        // A coordinator charts its whole farm: its own rate and its rigs'.
        let rate =
            snapshot.search.current_rate + snapshot.rigs.as_ref().map_or(0.0, |rigs| rigs.rate);
        self.record(rate, Vec::new(), snapshot.gpu_telemetry.clone(), now);
    }

    /// Records this frame for the charts: PHOTON's runtime
    /// alone, or a hash split's tokens each with its rate, or ELECTRIC.
    /// The GPUs' telemetry comes from PHOTON's runtime when it mines.
    fn record_frame(&mut self, photon: Option<&RuntimeSnapshot>, now: Instant) {
        let Some(tokens) = self.tokens.as_ref() else {
            if let Some(snapshot) = photon {
                self.record_sample(snapshot, now);
            }
            return;
        };
        let rates: Vec<f64> = tokens.split.iter().map(|row| row.rate).collect();
        let rate = if rates.is_empty() {
            tokens
                .electric
                .as_ref()
                .map_or(0.0, |electric| electric.rate)
        } else {
            rates.iter().sum()
        };
        let gpu = photon.map_or_else(
            || tokens.telemetry.clone(),
            |snapshot| snapshot.gpu_telemetry.clone(),
        );
        self.record(rate, rates, gpu, now);
    }

    /// Adds one chart sample unless the last is younger than the interval.
    fn record(
        &mut self,
        rate: f64,
        tokens: Vec<f64>,
        gpu: crate::telemetry::GpuTelemetry,
        now: Instant,
    ) {
        if self
            .last_history_sample
            .is_some_and(|sampled| now.duration_since(sampled) < HISTORY_SAMPLE_INTERVAL)
        {
            return;
        }
        if self.history.len() == HISTORY_CAP {
            self.history.pop_front();
        }
        let clean = |rate: f64| if rate.is_finite() { rate.max(0.0) } else { 0.0 };
        self.history.push_back(HistorySample {
            rate: clean(rate),
            gpu,
            tokens: tokens.into_iter().map(clean).collect(),
        });
        self.last_history_sample = Some(now);
    }

    /// Applies a `/chart` request, a chart key, or a menu change. Changes
    /// to the selection show the charts right away.
    fn apply_chart_request(&mut self, request: ChartRequest) {
        match request {
            ChartRequest::Toggle if self.charts.is_empty() => self.show_selected_charts(),
            ChartRequest::Toggle | ChartRequest::Off => self.charts.clear(),
            ChartRequest::On => self.show_selected_charts(),
            ChartRequest::Show(metrics) => {
                self.chart_selection = chart_order(&metrics);
                self.charts = self.chart_selection.clone();
            }
            ChartRequest::Add(metrics) => {
                let mut selection = self.chart_selection.clone();
                selection.extend(metrics);
                self.chart_selection = chart_order(&selection);
                self.charts = self.chart_selection.clone();
            }
            ChartRequest::Remove(metrics) => {
                self.chart_selection
                    .retain(|metric| !metrics.contains(metric));
                self.charts = self.chart_selection.clone();
            }
            ChartRequest::Options => {
                self.chart_options = Some(0);
                self.status_line =
                    "Chart options: arrows move, Space toggles, A all, N none, Enter closes".into();
                return;
            }
        }
        self.status_line = if self.charts.is_empty() {
            "Charts hidden. G shows them, O picks which.".into()
        } else {
            format!(
                "Charts: {}. G hides them, O picks which.",
                self.charts
                    .iter()
                    .map(|metric| metric.name())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
    }

    /// Shows the chosen charts, falling back to the defaults when none are
    /// chosen.
    fn show_selected_charts(&mut self) {
        if self.chart_selection.is_empty() {
            self.chart_selection = DEFAULT_CHARTS.to_vec();
        }
        self.charts = self.chart_selection.clone();
    }

    /// Handles a key while the chart options menu is open. Returns true
    /// when the key asks to quit.
    fn chart_options_key(&mut self, code: KeyCode) -> bool {
        let Some(cursor) = self.chart_options else {
            return false;
        };
        let count = ChartMetric::ALL.len();
        match code {
            KeyCode::Up | KeyCode::Char('k') => {
                self.chart_options = Some(cursor.checked_sub(1).unwrap_or(count - 1));
            }
            KeyCode::Down | KeyCode::Char('j') => self.chart_options = Some((cursor + 1) % count),
            KeyCode::Char(' ') | KeyCode::Char('x') => {
                let metric = ChartMetric::ALL[cursor];
                let request = if self.chart_selection.contains(&metric) {
                    ChartRequest::Remove(vec![metric])
                } else {
                    ChartRequest::Add(vec![metric])
                };
                self.apply_chart_request(request);
            }
            KeyCode::Char('a') | KeyCode::Char('A') => {
                self.apply_chart_request(ChartRequest::Show(ChartMetric::ALL.to_vec()));
            }
            KeyCode::Char('n') | KeyCode::Char('N') => {
                self.apply_chart_request(ChartRequest::Show(Vec::new()));
            }
            KeyCode::Enter | KeyCode::Esc | KeyCode::Char('o') | KeyCode::Char('O') => {
                self.chart_options = None;
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => return true,
            _ => {}
        }
        false
    }

    /// Adds a runtime event to the bounded terminal log.
    fn push_event(&mut self, message: String) {
        if self.events.len() == EVENT_HISTORY_CAP {
            self.events.pop_front();
        }
        self.events.push_back(message);
    }

    /// Updates GPU devices displayed by the setup wizard.
    fn set_devices(&mut self, devices: Vec<GpuDevice>) {
        self.devices = devices;
    }

    /// Opens the command palette for interactive input.
    fn open_command(&mut self, prefill: &str) {
        self.command_mode = true;
        self.command_input.clear();
        self.command_input.push_str(prefill);
        self.command_history_cursor = None;
        self.command_draft.clear();
        self.show_help = false;
        self.settings_mode = false;
        self.advanced_mode = false;
        self.donation_shown = false;
        self.logs_mode = false;
        self.connect = None;
    }

    /// Closes the command palette without applying its draft.
    fn cancel_command(&mut self) {
        self.command_mode = false;
        self.command_input.clear();
        self.command_history_cursor = None;
        self.command_draft.clear();
    }

    /// Commits a command and updates the bounded command history.
    fn finish_command(&mut self) -> String {
        let input = std::mem::take(&mut self.command_input);
        self.command_mode = false;
        self.command_history_cursor = None;
        self.command_draft.clear();
        let trimmed = input.trim();
        if !trimmed.is_empty() && self.command_history.back().map(String::as_str) != Some(trimmed) {
            if self.command_history.len() == COMMAND_HISTORY_CAP {
                self.command_history.pop_front();
            }
            self.command_history.push_back(trimmed.to_string());
        }
        input
    }

    /// Loads the preceding command from history into the palette.
    fn history_previous(&mut self) {
        if self.command_history.is_empty() {
            return;
        }
        let next = match self.command_history_cursor {
            Some(index) => index.saturating_sub(1),
            None => {
                self.command_draft = self.command_input.clone();
                self.command_history.len() - 1
            }
        };
        self.command_history_cursor = Some(next);
        self.command_input = self.command_history[next].clone();
    }

    /// Loads the next command from history into the palette.
    fn history_next(&mut self) {
        let Some(index) = self.command_history_cursor else {
            return;
        };
        if index + 1 < self.command_history.len() {
            let next = index + 1;
            self.command_history_cursor = Some(next);
            self.command_input = self.command_history[next].clone();
        } else {
            self.command_history_cursor = None;
            self.command_input = self.command_draft.clone();
        }
    }
}

/// Runs the interactive setup flow before starting mining.
#[allow(clippy::too_many_arguments)]
pub fn run_setup(
    config: RuntimeConfig,
    devices: Vec<GpuDevice>,
    prefer: BackendKind,
    default_gpus: &[GpuDevice],
    profile_path: &Path,
    profiles: MiningProfiles,
    sources_path: &Path,
    sources: SharedSources,
    cookies_path: &Path,
    overrides: SetupOverrides,
) -> Result<Option<SetupResult>, String> {
    let state = SetupFlow::for_setup(
        config,
        devices,
        prefer,
        default_gpus,
        profile_path,
        profiles,
        sources_path,
        sources,
        cookies_path,
        overrides,
    )?;
    run_setup_terminal(state)
}

impl SetupFlow {
    /// The setup the terminal and the desktop window (`SetupDriver`) run:
    /// the saved profiles, connections and cookie files, and the command
    /// line's overrides.
    #[allow(clippy::too_many_arguments)]
    fn for_setup(
        config: RuntimeConfig,
        devices: Vec<GpuDevice>,
        prefer: BackendKind,
        default_gpus: &[GpuDevice],
        profile_path: &Path,
        profiles: MiningProfiles,
        sources_path: &Path,
        sources: SharedSources,
        cookies_path: &Path,
        overrides: SetupOverrides,
    ) -> Result<Self, String> {
        let mut state = SetupFlow::new(config, devices, prefer, default_gpus)?;
        if !profiles.profiles.is_empty() {
            state.step = SetupStep::Profiles;
        }
        state.profiles = profiles;
        state.profile_path = Some(profile_path.to_path_buf());
        state.saved_choices = ProfileChoices::load(profile_path);
        // Your P2Pool peers, shared by every profile.
        state.p2pool_peers = load_p2pool_peers(profile_path);
        state.sources = sources;
        state.sources_path = Some(sources_path.to_path_buf());
        // The cookie files saved for nodes, read again each time
        // (the setup may have changed them).
        state.cookies = crate::config::NodeCookies::load_optional(cookies_path);
        state.cookies_path = Some(cookies_path.to_path_buf());
        state.overrides = overrides;
        // This computer, for the first screen's
        // network (a profile on another network looks again).
        state.look_here();
        state.apply_connections()?;
        Ok(state)
    }

    /// What the setup takes in before each draw: the checks' results and
    /// ELECTRIC's fee pot and its balance.
    fn poll(&mut self) {
        self.poll_local_node();
        self.refresh_electric_pot();
        self.poll_pot_balance();
    }

    /// How long the setup waits for a key before it draws again.
    fn wait(&self) -> Duration {
        // While the check for a node on this computer runs, wake up to show
        // its result as soon as it is in.
        // And while the fee pot shows, to show its balance.
        // And while this computer is searched.
        if self.checking_local_node() || self.finder.is_some() || self.watching_pot() {
            EVENT_POLL_INTERVAL
        } else {
            DRAW_INTERVAL
        }
    }

    /// What Start completes, for the terminal and the window alike: the
    /// profile saved with its choices, and the session to start.
    /// ELECTRIC and the hash split (#53) are saved as
    /// profiles too, with their choices beside them.
    fn finish(&mut self) -> Result<SetupResult, String> {
        let gpus = self.chosen_gpus();
        // The profile keeps its mode and pool values.
        let settings = self.profile_settings();
        let path = self
            .profile_path
            .clone()
            .ok_or("the setup has no profile file to save to")?;
        let mut profiles = self.profiles.clone();
        let before = self
            .active_profile
            .and_then(|index| profiles.profiles.get(index))
            .map(|profile| profile.name.clone());
        let profile_name = profiles
            .upsert(self.active_profile, &self.profile_name_input, settings)
            .and_then(|name| {
                profiles.save(&path)?;
                // The choices kept beside the profile, under
                // its new name if the name row renamed it.
                if let Some(old) = before.filter(|old| *old != name) {
                    ProfileChoices::rename(&path, &old, None)?;
                }
                ProfileChoices::save(&path, &name, &self.profile_choices())?;
                // A linked P2Pool's peers, in P2Pool's
                // own settings.
                if self.p2pool_linked() {
                    save_p2pool_peers(&path, &self.p2pool_peers)?;
                }
                save_last_profile(&path, &name)?;
                Ok(name)
            })?;
        // The saved profile is the open one now, so a setup that stays (the
        // window's) saves it again instead of adding another.
        self.active_profile = profiles
            .profiles
            .iter()
            .position(|profile| profile.name == profile_name);
        self.profiles = profiles;
        self.profile_name_input = profile_name.clone();
        self.saved_choices = ProfileChoices::load(&path);
        let own_gpus = self.electric || self.split;
        // The server's own P2Pool runs as the profile
        // saved it (standalone for a Non-custodial Pool).
        let mut config = self.config.clone();
        if let Some(p2pool) = self.p2pool_settings().filter(|_| !own_gpus) {
            config.p2pool = p2pool;
        }
        Ok(SetupResult {
            config,
            gpus,
            profile_name,
            server: if own_gpus { None } else { self.server_setup() },
            options: if own_gpus {
                ServerOptions::default()
            } else {
                self.server_options()
            },
            electric: self.electric,
            split: self.split.then(|| self.shares()),
        })
    }
}

/// Draws and processes setup screens in the terminal.
fn run_setup_terminal(mut state: SetupFlow) -> Result<Option<SetupResult>, String> {
    let stop = Arc::new(AtomicBool::new(false));
    crate::session_control::install_stop(&stop)?;
    let mut terminal = TerminalSession::enter()?;
    loop {
        if stop.load(Ordering::Relaxed) {
            return Ok(None);
        }
        state.poll();
        terminal
            .terminal
            .draw(|frame| render_setup(frame, &state))
            .map_err(|error| format!("draw mining setup: {error}"))?;

        // Always bound the input wait: a console signal may not produce a
        // crossterm key event, especially on Windows after a profile return.
        if !event::poll(state.wait())
            .map_err(|error| format!("read mining setup input: {error}"))?
        {
            continue;
        }
        let input = event::read().map_err(|error| format!("read mining setup input: {error}"))?;
        let Event::Key(key) = input else {
            continue;
        };
        if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
            continue;
        }

        match state.handle_key(key) {
            SetupAction::Continue => {}
            SetupAction::Cancel => return Ok(None),
            SetupAction::Complete => match state.finish() {
                Ok(result) => return Ok(Some(result)),
                Err(error) => state.status_line = error,
            },
        }
    }
}

/// Appends one Unix-timestamped line to the optional `PICKAXE_TUI_LOG` file.
pub(crate) fn append_tui_log(line: &str) {
    let Ok(path) = std::env::var("PICKAXE_TUI_LOG") else {
        return;
    };
    let seconds = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = std::io::Write::write_all(&mut file, format!("{seconds} {line}\n").as_bytes());
    }
}

/// Expected seconds between winners at `rate` candidates/s for a
/// little-endian hex PHOTON target, if both are known.
fn expected_winner_seconds(target_le_hex: &str, rate: f64, network: MiningNetwork) -> Option<f64> {
    if rate <= 0.0 {
        return None;
    }
    win_probability(target_le_hex, network).map(|probability| 1.0 / (probability * rate))
}

/// Chance that one candidate wins against a little-endian hex target under
/// the network's PHOTON deployment.
fn win_probability(target_le_hex: &str, network: MiningNetwork) -> Option<f64> {
    win_probability_for_rule(
        target_le_hex,
        MiningToken::Photon.photon_deployment(network).proof_rule,
    )
}

// Win odds follow the deployment's proof rule
// What: the v0 covenant compares ABS(hash), so digest bit 255 never matters
// and a candidate wins with probability target / 2^255. v3.2 requires a
// positive hash: target / 2^256.
// Why: mainnet moved to v3.2 on 2026-10-03, but the odds still treated
// mainnet as v0, so the dashboard and expected_winner_s promised twice the
// real win rate.
// Check: display only; the search and the winner checks already apply the
// rule. Look here if the dashboard's odds disagree with the observed wins.
fn win_probability_for_rule(target_le_hex: &str, rule: ProofRule) -> Option<f64> {
    let bytes = hex::decode(target_le_hex.trim()).ok()?;
    if bytes.len() != 32 {
        return None;
    }
    let probability = bytes
        .iter()
        .rev()
        .fold(0.0_f64, |value, byte| value * 256.0 + f64::from(*byte))
        / match rule {
            ProofRule::Absolute => 2f64.powi(255),
            ProofRule::Positive => 2f64.powi(256),
        };
    (probability > 0.0).then_some(probability)
}

/// Formats the periodic status line for the TUI observation log.
pub(crate) fn tui_status_line(snapshot: &RuntimeSnapshot) -> String {
    let expected = expected_winner_seconds(
        &snapshot.photon_target_le,
        snapshot.search.rate,
        snapshot.network,
    )
    .map(|seconds| format!("{seconds:.0}"))
    .unwrap_or_else(|| "n/a".into());
    // A rig also logs each GPU's recent rate and status.
    let gpus = if snapshot.gpus.len() > 1 {
        let each = snapshot
            .gpus
            .iter()
            .zip(&snapshot.search.gpus)
            .map(|(gpu, search)| {
                format!(
                    "{}:{}={:.0}/{:?}",
                    gpu.backend.as_str(),
                    gpu.device,
                    search.active_rate,
                    search.status
                )
                .to_ascii_lowercase()
            })
            .collect::<Vec<_>>();
        format!(" gpus={}", each.join(","))
    } else {
        String::new()
    };
    format!(
        "status state={:?} waiting_for_job={} key_rotations={} intensity={} rate={:.0} avg_rate={:.0} peak_rate={:.0} expected_winner_s={} reconnects={} rotations={} job_changes={} checks={} batches={} candidates={} verified_winners={} stale_winners={} rejected_winners={} pending_winners={}{gpus} height={} target_le={} endpoint={} last_error={}",
        snapshot.state,
        snapshot.search.waiting_for_job,
        snapshot.search.key_rotations,
        snapshot.search.intensity,
        snapshot.search.current_rate,
        snapshot.search.rate,
        snapshot.search.peak_rate,
        expected,
        snapshot.reconnects,
        snapshot.endpoint_rotations,
        snapshot.job_changes,
        snapshot.state_checks,
        snapshot.search.batches,
        snapshot.search.candidates,
        snapshot.verified_winners,
        snapshot.stale_winners,
        snapshot.search.rejected_winners,
        snapshot.pending_winners,
        snapshot.height,
        if snapshot.photon_target_le.is_empty() {
            "n/a"
        } else {
            snapshot.photon_target_le.as_str()
        },
        redact_endpoint(&snapshot.endpoint),
        snapshot.last_error.as_deref().unwrap_or("none"),
    )
}

/// Runs the mining terminal event loop until exit.
pub fn run(
    supervisor: RuntimeSupervisor,
    devices: Vec<GpuDevice>,
) -> Result<RuntimeSnapshot, String> {
    let stop = Arc::new(AtomicBool::new(false));
    crate::session_control::install_stop(&stop)?;
    let initial = supervisor.snapshot();
    // A window showing sessions (`pickaxe gui`) shows this one too.
    if sessions_shown_elsewhere() {
        let token = crate::hash_split::SplitToken::Gpu(crate::config::MiningToken::Photon);
        let shown = run_miners(
            &Miners {
                network: initial.network,
                runtimes: vec![(token, &supervisor)],
                electric: None,
                split: None,
                stop: Some(&stop),
            },
            &devices,
            &|| stop.load(Ordering::Relaxed),
        );
        let last = supervisor.stop();
        return shown.map(|()| last);
    }
    let mut state = TuiState::new(&initial);
    state.set_devices(devices);
    let mut terminal = TerminalSession::enter()?;
    let mut quit = false;
    // Only a finished B request opens profiles; q, Ctrl+C or a signal while
    // pending rewards settle still quit.
    let mut to_profiles = false;
    let mut last_draw = Instant::now() - DRAW_INTERVAL;

    let mut last_status_log: Option<Instant> = None;
    while !quit && !stop.load(Ordering::Relaxed) {
        let snapshot = supervisor.snapshot();
        if state.profiles_ready(snapshot.pending_winners > 0, Instant::now()) {
            to_profiles = true;
            break;
        }
        state.record_sample(&snapshot, Instant::now());

        for event in supervisor.drain_events() {
            append_tui_log(&format!("event {}", event_log_text(&event)));
            state.push_event(event_log_text(&event));
        }

        if last_draw.elapsed() >= DRAW_INTERVAL {
            terminal
                .terminal
                .draw(|frame| render(frame, &snapshot, &state))
                .map_err(|error| format!("draw terminal UI: {error}"))?;
            last_draw = Instant::now();
        }

        if last_status_log.is_none_or(|logged| logged.elapsed() >= STATUS_LOG_INTERVAL) {
            append_tui_log(&tui_status_line(&snapshot));
            last_status_log = Some(Instant::now());
        }

        if event::poll(EVENT_POLL_INTERVAL)
            .map_err(|error| format!("poll terminal input: {error}"))?
        {
            if let Event::Key(key) =
                event::read().map_err(|error| format!("read terminal input: {error}"))?
            {
                if key.kind == KeyEventKind::Press || key.kind == KeyEventKind::Repeat {
                    quit = handle_key(key, &supervisor, &snapshot, &mut state)?;
                }
            }
        }
    }

    drop(terminal);
    if to_profiles && !stop.load(Ordering::Relaxed) {
        crate::session_control::request_profiles();
    }
    Ok(supervisor.stop())
}

/// Returns the render interval for a benchmark run.
pub(crate) fn benchmark_draw_interval() -> Duration {
    DRAW_INTERVAL
}

/// Measures terminal redraw overhead during a GPU benchmark.
pub(crate) fn benchmark_render_load(stop: Arc<AtomicBool>) -> Result<u64, String> {
    let mut snapshot = RuntimeSnapshot {
        state: SupervisorState::Mining,
        host_fee: None,
        gpu_backend: "cuda".into(),
        gpu_device: 0,
        gpus: Vec::new(),
        generation_id: 1,
        network: MiningNetwork::Mainnet,
        fee_scheme: crate::config::MiningToken::Photon
            .fee_policy(MiningNetwork::Mainnet)
            .scheme,
        payout_address: "bitcoincash:qbenchmark".into(),
        endpoint: "offline-benchmark".into(),
        height: 1,
        baton_txid: "00".repeat(32),
        baton_vout: 0,
        photon_target_le: String::new(),
        state_checks: 1,
        transient_refresh_failures: 0,
        transport_failures: 0,
        consecutive_refresh_failures: 0,
        source_degraded: false,
        job_changes: 0,
        reconnects: 0,
        endpoint_rotations: 0,
        stale_winners: 0,
        verified_winners: 0,
        pending_winners: 0,
        last_error: None,
        search: Default::default(),
        gpu_telemetry: Default::default(),
        rigs: None,
        job_source: Default::default(),
        started_at: 0,
        token_donation: crate::donation::TokenDonation::from_bps(400),
        donation_default: crate::donation::TokenDonation::from_bps(400),
        next_donation: None,
    };
    snapshot.search.intensity = 100;
    snapshot.search.rate = 500_000.0;

    let state = TuiState::new(&snapshot);
    let backend = CrosstermBackend::new(io::sink());
    let mut terminal = Terminal::with_options(
        backend,
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(
                0,
                0,
                BENCHMARK_TERMINAL_WIDTH,
                BENCHMARK_TERMINAL_HEIGHT,
            )),
        },
    )
    .map_err(|error| format!("create Ratatui benchmark terminal: {error}"))?;
    let started = Instant::now();
    let mut next_draw = Instant::now();
    let mut draws = 0u64;

    while !stop.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= next_draw {
            draws = draws.saturating_add(1);
            snapshot.search.candidates = draws.saturating_mul(100_000);
            snapshot.search.batches = draws;
            snapshot.search.elapsed_secs = started.elapsed().as_secs();
            terminal
                .draw(|frame| render(frame, &snapshot, &state))
                .map_err(|error| format!("draw Ratatui benchmark frame: {error}"))?;
            next_draw += DRAW_INTERVAL;
            continue;
        }

        let sleep_for = next_draw
            .saturating_duration_since(now)
            .min(Duration::from_millis(10));
        if !sleep_for.is_zero() {
            thread::sleep(sleep_for);
        }
    }

    Ok(draws)
}

/// Handles keyboard input for the active terminal view.
fn handle_key(
    key: KeyEvent,
    supervisor: &RuntimeSupervisor,
    snapshot: &RuntimeSnapshot,
    state: &mut TuiState,
) -> Result<bool, String> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
        return Ok(true);
    }
    if state.profiles_requested && key.code == KeyCode::Esc {
        state.profiles_requested = false;
        state.profile_idle_since = None;
        state.status_line.clear();
        if !state.profile_was_paused {
            supervisor.resume()?;
        }
        return Ok(false);
    }

    if state.command_mode {
        match key.code {
            KeyCode::Esc => {
                state.cancel_command();
            }
            KeyCode::Enter => {
                let input = state.finish_command();
                match parse_palette_command(&input) {
                    Ok(command) => {
                        return apply_palette_command(command, supervisor, snapshot, state)
                    }
                    Err(error) => state.status_line = error,
                }
            }
            KeyCode::Backspace => {
                state.command_input.pop();
                state.command_history_cursor = None;
            }
            KeyCode::Up => state.history_previous(),
            KeyCode::Down => state.history_next(),
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                state.command_input.push(ch);
                state.command_history_cursor = None;
            }
            _ => {}
        }
        return Ok(false);
    }

    if state.chart_options.is_some() {
        return Ok(state.chart_options_key(key.code));
    }

    if state.show_help {
        match key.code {
            KeyCode::Esc | KeyCode::Char('?') => state.show_help = false,
            KeyCode::Char('q') | KeyCode::Char('Q') => return Ok(true),
            _ => {}
        }
        return Ok(false);
    }

    // Pickaxe's own update: U downloads it, never restarts this session.
    if !(state.advanced_mode || state.logs_mode || state.settings_mode) {
        if let Some(crate::update::Press::Said(text)) = update_key(key.code, false) {
            state.status_line = text;
            return Ok(false);
        }
    }

    // Advanced settings: d shows the token donation; then Left/Right move
    // it in 0.5% steps, never below the token's minimum. It applies to
    // every GPU and rig at once and is saved to the profile when mining
    // stops.
    if state.advanced_mode {
        match key.code {
            KeyCode::Esc | KeyCode::Char('a') | KeyCode::Char('A') => state.advanced_mode = false,
            KeyCode::Char('d') | KeyCode::Char('D') => state.donation_shown = !state.donation_shown,
            KeyCode::Left | KeyCode::Right | KeyCode::Char('-') | KeyCode::Char('+')
                if !state.donation_shown =>
            {
                state.donation_shown = true;
            }
            KeyCode::Left | KeyCode::Right | KeyCode::Char('-') | KeyCode::Char('+') => {
                let raise = matches!(key.code, KeyCode::Right | KeyCode::Char('+'));
                let current = snapshot.saved_donation();
                let next = current.adjusted(raise).raised_to(snapshot.donation_default);
                if next == current {
                    state.status_line = if raise {
                        "The donation is at its highest.".into()
                    } else {
                        "The donation is at its lowest.".into()
                    };
                } else {
                    apply_result(
                        supervisor.set_donation(next),
                        &format!("Donation {next} · restart to apply"),
                        state,
                    );
                }
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => return Ok(true),
            _ => {}
        }
        return Ok(false);
    }

    // Connection info: a number copies that address's rig command.
    if let Some(lines) = state.connect.as_ref() {
        match key.code {
            KeyCode::Esc | KeyCode::Char('i') | KeyCode::Char('I') => state.connect = None,
            KeyCode::Char(digit @ '1'..='9') => {
                if let Some((place, command)) = lines.get(digit as usize - '1' as usize) {
                    state.status_line = if crate::reach::copy(command) {
                        format!("Copied the rig command for {}.", place.label())
                    } else {
                        "Could not copy; select the command with the mouse.".into()
                    };
                }
            }
            KeyCode::Char('q') | KeyCode::Char('Q') => return Ok(true),
            _ => {}
        }
        return Ok(false);
    }

    if state.settings_mode {
        match key.code {
            KeyCode::Esc => {
                state.settings_mode = false;
                return Ok(false);
            }
            KeyCode::Char('a') | KeyCode::Char('A') => {
                state.open_command("address ");
                return Ok(false);
            }
            KeyCode::Char('f') | KeyCode::Char('F') => {
                state.open_command("endpoint ");
                return Ok(false);
            }
            _ => {}
        }
    }

    if state.logs_mode {
        match key.code {
            KeyCode::Esc | KeyCode::Char('l') | KeyCode::Char('L') => state.logs_mode = false,
            KeyCode::Char('q') | KeyCode::Char('Q') => return Ok(true),
            _ => {}
        }
        return Ok(false);
    }

    match key.code {
        KeyCode::Char('b') | KeyCode::Char('B') => {
            state.request_profiles(snapshot.state == SupervisorState::Paused);
            supervisor.pause()?;
            Ok(false)
        }
        KeyCode::Char('q') | KeyCode::Char('Q') => Ok(true),
        KeyCode::Char('?') => {
            state.show_help = true;
            Ok(false)
        }
        KeyCode::Char('s') | KeyCode::Char('S') => {
            state.settings_mode = !state.settings_mode;
            Ok(false)
        }
        KeyCode::Char('a') | KeyCode::Char('A') => {
            state.advanced_mode = true;
            state.donation_shown = false;
            state.settings_mode = false;
            Ok(false)
        }
        // Connection info, on a coordinator.
        KeyCode::Char('i') | KeyCode::Char('I') => {
            match snapshot.rigs.as_ref() {
                Some(rigs) => {
                    state.connect = Some(crate::rigs::join_lines(
                        rigs,
                        snapshot.network,
                        crate::reach::Interfaces::detect(),
                    ));
                    state.settings_mode = false;
                }
                None => {
                    state.status_line =
                        "Connection info is for a coordinator (--rigs-listen).".into()
                }
            }
            Ok(false)
        }
        KeyCode::Char('/') | KeyCode::Char(':') | KeyCode::Char('c') | KeyCode::Char('C') => {
            state.open_command("");
            Ok(false)
        }
        KeyCode::Char('p') | KeyCode::Char('P') | KeyCode::Char(' ') => {
            toggle_pause(supervisor, snapshot, state)?;
            Ok(false)
        }
        KeyCode::Char('r') | KeyCode::Char('R') => {
            apply_result(supervisor.reconnect(), "Reconnect requested", state);
            Ok(false)
        }
        KeyCode::Char('g') | KeyCode::Char('G') => {
            state.apply_chart_request(ChartRequest::Toggle);
            Ok(false)
        }
        KeyCode::Char('o') | KeyCode::Char('O') => {
            state.apply_chart_request(ChartRequest::Options);
            Ok(false)
        }
        KeyCode::Char('+') | KeyCode::Char(']') => {
            adjust_intensity(supervisor, snapshot, 10, state);
            Ok(false)
        }
        KeyCode::Char('-') | KeyCode::Char('[') => {
            adjust_intensity(supervisor, snapshot, -10, state);
            Ok(false)
        }
        KeyCode::Up | KeyCode::Right => {
            adjust_intensity(supervisor, snapshot, 5, state);
            Ok(false)
        }
        KeyCode::Down | KeyCode::Left => {
            adjust_intensity(supervisor, snapshot, -5, state);
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// Changes GPU intensity from a keyboard shortcut.
fn adjust_intensity(
    supervisor: &RuntimeSupervisor,
    snapshot: &RuntimeSnapshot,
    delta: i16,
    state: &mut TuiState,
) {
    let current = i16::from(snapshot.search.intensity);
    let next = (current + delta).clamp(10, 100) as u8;
    if next == snapshot.search.intensity {
        state.status_line = format!("Intensity already at {next}%");
        return;
    }
    apply_result(
        supervisor.set_intensity(next),
        &format!("Intensity set to {next}%"),
        state,
    );
}

/// Switches GPU mining between paused and running states.
fn toggle_pause(
    supervisor: &RuntimeSupervisor,
    snapshot: &RuntimeSnapshot,
    state: &mut TuiState,
) -> Result<(), String> {
    let result = if snapshot.state == SupervisorState::Paused {
        supervisor.resume()
    } else {
        supervisor.pause()
    };
    let success = if snapshot.state == SupervisorState::Paused {
        "Mining resumed"
    } else {
        "Mining paused"
    };
    apply_result(result, success, state);
    Ok(())
}

/// Applies a parsed palette command to the running miner.
fn apply_palette_command(
    command: PaletteCommand,
    supervisor: &RuntimeSupervisor,
    snapshot: &RuntimeSnapshot,
    state: &mut TuiState,
) -> Result<bool, String> {
    match command {
        PaletteCommand::SetIntensity(value) => {
            apply_result(
                supervisor.set_intensity(value),
                &format!("Intensity set to {value}%"),
                state,
            );
        }
        PaletteCommand::Pause => apply_result(supervisor.pause(), "Mining paused", state),
        PaletteCommand::Resume => apply_result(supervisor.resume(), "Mining resumed", state),
        PaletteCommand::Reconnect => {
            apply_result(supervisor.reconnect(), "Reconnect requested", state)
        }
        PaletteCommand::SetPayout(address) => apply_result(
            supervisor.set_payout(address),
            "Payout address updated",
            state,
        ),
        PaletteCommand::SetEndpoint(Some(endpoint)) => apply_result(
            supervisor.set_fulcrum_endpoint(endpoint),
            "Fulcrum endpoint updated; reconnecting",
            state,
        ),
        PaletteCommand::SetEndpoint(None) => apply_result(
            supervisor.clear_fulcrum_endpoint(),
            "Custom Fulcrum endpoint cleared; reconnecting",
            state,
        ),
        PaletteCommand::Status => {
            let status = format!(
                "generation={} height={} rate={} avg={} peak={} target={} pending={}",
                snapshot.generation_id,
                snapshot.height,
                crate::telemetry::format_hash_rate(snapshot.search.current_rate),
                crate::telemetry::format_hash_rate(snapshot.search.rate),
                crate::telemetry::format_hash_rate(snapshot.search.peak_rate),
                crate::telemetry::format_photon_target(&snapshot.photon_target_le),
                snapshot.pending_winners
            );
            state.status_line = status.clone();
            state.push_event(format!("status: {status}"));
        }
        PaletteCommand::Config => {
            let config = format!(
                "config: gpu={} intensity={} payout={} endpoint={} generation={}",
                gpu_list(snapshot).to_ascii_lowercase(),
                snapshot.search.intensity,
                shorten(&snapshot.payout_address, 42),
                shorten(&redact_endpoint(&snapshot.endpoint), 42),
                snapshot.generation_id,
            );
            state.status_line = "Effective configuration added to runtime log".into();
            state.push_event(config);
        }
        PaletteCommand::Logs => {
            state.logs_mode = true;
            state.status_line = format!(
                "Runtime log focused ({} bounded events)",
                state.events.len()
            );
        }
        PaletteCommand::Devices => {
            if state.devices.is_empty() {
                state.push_event(format!(
                    "mining on {} (startup device catalog unavailable)",
                    gpu_list(snapshot)
                ));
            } else {
                state.push_event(format!(
                    "devices: {} detected at startup",
                    state.devices.len()
                ));
                let lines = state
                    .devices
                    .iter()
                    .map(|device| {
                        format!(
                            "device {}:{} {} {} | {}",
                            device.backend.as_str(),
                            device.index,
                            device.vendor,
                            device.name,
                            device.detail
                        )
                    })
                    .collect::<Vec<_>>();
                for line in lines {
                    state.push_event(line);
                }
            }
            state.status_line = "GPU device catalog added to runtime log".into();
        }
        PaletteCommand::Backend => {
            let backend = if snapshot.gpus.len() > 1
                || (snapshot.gpus.is_empty() && snapshot.rigs.is_some())
            {
                format!("GPUs: {}", gpu_list(snapshot))
            } else {
                format!(
                    "backend: {} device {}",
                    snapshot.gpu_backend.to_ascii_uppercase(),
                    snapshot.gpu_device
                )
            };
            state.status_line = backend.clone();
            state.push_event(backend);
        }
        PaletteCommand::Benchmark => {
            let message =
                "Benchmark not started: quit mining and run `pickaxe benchmark`; live mining remains active";
            state.status_line = message.into();
            state.push_event(message.into());
        }
        PaletteCommand::Charts(request) => state.apply_chart_request(request),
        PaletteCommand::Split | PaletteCommand::Electric | PaletteCommand::Pot => {
            state.status_line = "Use setup to start ELECTRIC or a hash split.".into();
        }
        PaletteCommand::Help => state.show_help = true,
        PaletteCommand::Quit => return Ok(true),
    }
    Ok(false)
}

/// Parses `/chart` arguments: none shows the ticked charts, `options`
/// opens the chart menu; also `on`, `off`, `all`, `add <names>`,
/// `remove <names>`, or a list of names to show exactly those charts.
fn parse_chart_request(argument: &str) -> Result<PaletteCommand, String> {
    let words = argument
        .split(|c: char| c.is_whitespace() || c == ',')
        .filter(|word| !word.is_empty())
        .collect::<Vec<_>>();
    let names = |names: &[&str]| -> Result<Vec<ChartMetric>, String> {
        if names.is_empty() {
            return Err("name at least one chart: hash temp power fan util clock".into());
        }
        let mut metrics = Vec::new();
        for name in names {
            let metric = ChartMetric::parse(name).ok_or_else(|| {
                format!("unknown chart {name}. Charts: hash temp power fan util clock.")
            })?;
            if !metrics.contains(&metric) {
                metrics.push(metric);
            }
        }
        Ok(metrics)
    };
    let first = words.first().map(|word| word.to_ascii_lowercase());
    let request = match first.as_deref() {
        None | Some("on" | "show") if words.len() <= 1 => ChartRequest::On,
        Some("options" | "menu" | "choose" | "pick") if words.len() == 1 => ChartRequest::Options,
        Some("off" | "hide" | "none") if words.len() == 1 => ChartRequest::Off,
        Some("all") if words.len() == 1 => ChartRequest::Show(ChartMetric::ALL.to_vec()),
        Some("add" | "+") => ChartRequest::Add(names(&words[1..])?),
        Some("remove" | "rm" | "del" | "-") => ChartRequest::Remove(names(&words[1..])?),
        _ => ChartRequest::Show(names(&words)?),
    };
    Ok(PaletteCommand::Charts(request))
}

/// Shows the result of a palette command in the event log.
fn apply_result(result: Result<(), String>, success: &str, state: &mut TuiState) {
    match result {
        Ok(()) => {
            state.status_line = success.into();
            state.push_event(success.into());
        }
        Err(error) => {
            state.status_line = format!("Error: {error}");
            state.push_event(format!("Control rejected: {error}"));
        }
    }
}

/// Parses interactive text into a runtime control command.
fn parse_palette_command(input: &str) -> Result<PaletteCommand, String> {
    let trimmed = input
        .trim()
        .strip_prefix('/')
        .unwrap_or(input.trim())
        .trim();
    if trimmed.is_empty() {
        return Err("Command required. Try help.".into());
    }
    let mut parts = trimmed.splitn(2, char::is_whitespace);
    let command = parts.next().unwrap_or_default().to_ascii_lowercase();
    let argument = parts.next().unwrap_or_default().trim();

    match command.as_str() {
        "intensity" => {
            let value: u8 = argument
                .parse()
                .map_err(|_| "usage: intensity <10-100>".to_string())?;
            if !(10..=100).contains(&value) {
                return Err("intensity must be 10..=100".into());
            }
            Ok(PaletteCommand::SetIntensity(value))
        }
        "pause" => Ok(PaletteCommand::Pause),
        "resume" => Ok(PaletteCommand::Resume),
        "reconnect" => Ok(PaletteCommand::Reconnect),
        "wallet" | "address" | "payout" => {
            if argument.is_empty() {
                Err("usage: address <cashaddr>".into())
            } else {
                Ok(PaletteCommand::SetPayout(argument.into()))
            }
        }
        "endpoint" | "fulcrum" => {
            if argument.eq_ignore_ascii_case("clear") || argument.eq_ignore_ascii_case("auto") {
                Ok(PaletteCommand::SetEndpoint(None))
            } else if argument.is_empty() {
                Err("usage: endpoint <wss://...> | endpoint auto".into())
            } else {
                Ok(PaletteCommand::SetEndpoint(Some(argument.into())))
            }
        }
        "status" => Ok(PaletteCommand::Status),
        "config" => Ok(PaletteCommand::Config),
        "logs" | "log" => Ok(PaletteCommand::Logs),
        "devices" | "gpus" => Ok(PaletteCommand::Devices),
        "backend" => Ok(PaletteCommand::Backend),
        "benchmark" | "bench" => Ok(PaletteCommand::Benchmark),
        "chart" | "charts" | "graph" | "graphs" => parse_chart_request(argument),
        "split" if argument.is_empty() => Ok(PaletteCommand::Split),
        "split" => Err(
            "usage: split. The shares change in [S] settings: Enter opens one, ←/→ moves it 5%."
                .into(),
        ),
        "electric" => match argument.to_ascii_lowercase().as_str() {
            "" | "status" => Ok(PaletteCommand::Electric),
            "pot" | "qr" | "fund" => Ok(PaletteCommand::Pot),
            _ => Err("usage: electric | electric pot".into()),
        },
        "pot" | "fee" | "feepot" | "qr" => Ok(PaletteCommand::Pot),
        "help" | "?" => Ok(PaletteCommand::Help),
        "quit" | "exit" => Ok(PaletteCommand::Quit),
        _ => Err(format!("unknown command {command}. Try help.")),
    }
}

// Pickaxe's own updates in the terminal
// What: the update notice ("Pickaxe v0.0.5 available · U to update",
// "Updating… 42%", "Updated to v0.0.5 · restart to apply") sits on the
// right of the top border of the setup and the mining dashboards, so it
// takes no line of its own. U acts on it, X hides it. A restart happens
// only from the profiles, where no session runs.
// Look here if: the notice covers the heading, or U does something while a
// text field is open.
/// `block` with the update notice on its top border's right, if there is
/// one.
pub(crate) fn with_update_notice(block: Block<'static>) -> Block<'static> {
    notice_on_border(
        block,
        crate::update::updater().and_then(crate::update::Updater::notice),
    )
}

/// `block` with `notice` on its top border's right.
fn notice_on_border(block: Block<'static>, notice: Option<String>) -> Block<'static> {
    match notice {
        Some(notice) => block.title_top(
            Line::from(Span::styled(
                format!(" {notice} "),
                Style::default().fg(Color::Yellow),
            ))
            .right_aligned(),
        ),
        None => block,
    }
}

/// U and X for the update notice: U updates (or, `between_sessions`,
/// restarts into an installed update), X hides the notice. None when the
/// key is not theirs.
pub(crate) fn update_key(code: KeyCode, between_sessions: bool) -> Option<crate::update::Press> {
    let updater = crate::update::updater()?;
    match code {
        KeyCode::Char('u' | 'U') => Some(updater.press(between_sessions)),
        KeyCode::Char('x' | 'X') if updater.notice().is_some() => {
            updater.dismiss();
            Some(crate::update::Press::Said(String::new()))
        }
        _ => None,
    }
}

/// The settings row's Left/Right: on, notify, off. The status line's
/// answer (empty when saved).
fn step_updates(forward: bool) -> String {
    let mut settings = crate::update::settings();
    settings.set_mode(settings.mode().next(forward));
    crate::update::save_settings(&settings)
        .err()
        .unwrap_or_default()
}

/// Renders the current setup screen.
fn render_setup(frame: &mut Frame<'_>, state: &SetupFlow) {
    let area = frame.area();
    // The fee pot full-screen takes the whole terminal, so its
    // QR code fits whole even in small windows.
    if state.step == SetupStep::Settings && state.pot_view && state.electric_in_use() {
        render_electric_pot_full(frame, area, state);
        return;
    }
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(10),
            Constraint::Length(4),
        ])
        .split(area);
    frame.render_widget(
        Paragraph::new(format!("PICKAXE MINER   {}", setup_heading(state)))
            .block(with_update_notice(Block::default().borders(Borders::ALL))),
        rows[0],
    );
    match state.step {
        SetupStep::Profiles => render_setup_profiles(frame, rows[1], state),
        SetupStep::Hardware => render_setup_hardware(frame, rows[1], state),
        SetupStep::Network => render_setup_network(frame, rows[1], state),
        SetupStep::Token => render_setup_token(frame, rows[1], state),
        SetupStep::Settings => render_setup_settings(frame, rows[1], state),
        SetupStep::Connections => render_setup_connections(frame, rows[1], state),
        SetupStep::Gpus => render_setup_gpus(frame, rows[1], state),
        SetupStep::TailscalePeers => render_setup_tailscale(frame, rows[1], state),
    }
    let keys = setup_keys(state);
    let message = if state.status_line.is_empty() {
        keys.to_string()
    } else {
        format!("{keys}\n{}", state.status_line)
    };
    frame.render_widget(
        Paragraph::new(message)
            .block(Block::default().borders(Borders::ALL))
            .wrap(Wrap { trim: false }),
        rows[2],
    );
}

// The setup's screens as plain text
// What: each setup screen's rows, values, hints and notes come from one
// function per screen (`profile_items`, `settings_line`, `pot_text`, ...)
// that returns plain pieces of text; the terminal draws them with ratatui
// and the desktop window (`window::SetupDriver`) with egui.
// Why: the window drives this setup instead of a copy of it, and both must
// always say the same words.
// Look here if: the terminal and the window show a row differently.
/// The setup's heading after "PICKAXE MINER": the step, or the settings'
/// mode and profile.
fn setup_heading(state: &SetupFlow) -> String {
    let network = network_label(state.config.network);
    match state.step {
        SetupStep::Profiles => "Profiles".to_string(),
        SetupStep::Hardware => "Setup   1/4 Hardware".to_string(),
        SetupStep::Network => "Setup   2/4 Network".to_string(),
        SetupStep::Token => "Setup   3/4 Token".to_string(),
        SetupStep::Settings
        | SetupStep::Connections
        | SetupStep::Gpus
        | SetupStep::TailscalePeers => {
            let what = match state.mode {
                MiningMode::Gpu if state.split => format!("GPU · {network} · hash split"),
                MiningMode::Gpu if state.electric => format!("GPU · {network} · ELECTRIC"),
                MiningMode::Gpu => format!("GPU · {network} · {}", state.config.token.as_str()),
                MiningMode::Asic => {
                    format!("ASIC · {network} · {}", ASIC_TARGETS[state.asic_target])
                }
                MiningMode::Pool => {
                    format!("Pool · {network} · {}", POOL_TARGETS[state.pool_target])
                }
            };
            let who = if state.profile_name_input.trim().is_empty() {
                "new profile".to_string()
            } else {
                format!("profile: {}", state.profile_name_input.trim())
            };
            format!("Settings · {what}   {who}")
        }
    }
}

/// The keys of the screen shown, as the footer names them.
fn setup_keys(state: &SetupFlow) -> &'static str {
    if state.editing.is_some() {
        return "[Type] edit   [Enter] save   [Esc] cancel";
    }
    match state.step {
        SetupStep::Profiles if state.profile_delete_pending => "[Y] delete   [N] keep",
        SetupStep::Profiles => {
            "[Up/Down] choose   [Enter] open   [R] rename   [D] delete   [Esc] quit"
        }
        SetupStep::Hardware | SetupStep::Network => "[Up/Down] choose   [Enter] next   [Esc] back",
        SetupStep::Token if state.mode != MiningMode::Gpu => {
            "[Up/Down] choose   [Enter] next   [Esc] back"
        }
        SetupStep::Token => {
            "[Up/Down] choose   [Type] search name, category or covenant   [Enter] select   [Esc] back"
        }
        // One 78-column line, so an 80-column window keeps
        // the second footer row for the status line (Start's warnings).
        SetupStep::Settings if state.electric_in_use() => {
            "[Up/Down] row  [Left/Right] change  [Enter] edit/start  [F] pot QR  [Esc] back"
        }
        SetupStep::Settings => {
            "[Up/Down] row   [Left/Right] change   [Enter] edit / start   [Esc] back"
        }
        // Another computer, Tailscale, cookie files.
        SetupStep::Connections if state.connection_kind == ConnectionKind::Node => {
            "[Up/Down] choose  [Enter] add/edit  [Del] remove  [F] other PC  [T] Tailscale  [C] cookie file  [Esc] done"
        }
        SetupStep::Connections => {
            "[Up/Down] choose  [Enter] add/edit  [Del] remove  [F] other PC  [T] Tailscale  [Esc] done"
        }
        SetupStep::TailscalePeers => "[Up/Down] choose   [Enter] look there   [Esc] back",
        SetupStep::Gpus => {
            "[Up/Down] choose   [Space] mine on it or not   [A] all   [Enter/Esc] done"
        }
    }
}

fn selection_marker(selected: bool) -> &'static str {
    if selected {
        ">"
    } else {
        " "
    }
}

fn dim(text: impl Into<String>) -> Span<'static> {
    Span::styled(text.into(), Style::default().fg(Color::DarkGray))
}

/// A piece of setup text as the terminal draws it.
fn span(piece: Piece) -> Span<'static> {
    match piece.tone {
        Tone::Plain => Span::raw(piece.text),
        Tone::Dim => dim(piece.text),
        Tone::Warn => Span::styled(piece.text, Style::default().fg(Color::Yellow)),
        Tone::Good => Span::styled(piece.text, Style::default().fg(Color::Green)),
    }
}

/// A line of setup text as the terminal draws it.
fn line(pieces: Vec<Piece>) -> Line<'static> {
    Line::from(pieces.into_iter().map(span).collect::<Vec<_>>())
}

/// `head`, then an item's value, as one line.
fn item_line(head: String, item: SetupItem) -> Line<'static> {
    let mut spans = vec![Span::raw(head)];
    spans.extend(item.value.into_iter().map(span));
    Line::from(spans)
}

/// Shows the text being typed, or the stored value, or a hint when empty.
fn edit_value(state: &SetupFlow, field: TextField, value: &str, hint: &str) -> Piece {
    if state.editing == Some(field) {
        Piece::plain(format!("{}_", state.text_input))
    } else if value.trim().is_empty() {
        Piece::dim(hint)
    } else {
        Piece::plain(value)
    }
}

/// A profile's line in the list names its mode. It never shows
/// a pool's address or key, or any payout or fee address.
fn profile_summary(
    settings: &SavedConfig,
    network: MiningNetwork,
    device: &str,
    choices: Option<&ProfileChoices>,
) -> String {
    let network = network_label(network);
    // ELECTRIC or a hash split instead of the saved token.
    let label = choices.and_then(ProfileChoices::token_label);
    let token = label
        .as_deref()
        .unwrap_or(settings.token.as_deref().unwrap_or("PHOTON"));
    let Some(server) = &settings.server else {
        return format!("GPU · {network} · {token} · {device}");
    };
    let fee = server
        .pool_fee
        .map(|fee| format!(" · fee {fee}"))
        .unwrap_or_default();
    match server.mode {
        SavedMode::GpuRig => format!("GPU rig · {network} · {token} · {device}"),
        // A farm, and a token instead of BCH.
        SavedMode::GpuFarm => format!(
            "GPU farm · {network} · {token} · rigs :{}",
            server.rig_port.unwrap_or(DEFAULT_RIG_PORT)
        ),
        SavedMode::AsicSolo if server.asic_token.is_some() => format!(
            "ASIC token · {network} · {}",
            server.asic_token.as_deref().unwrap_or_default()
        ),
        SavedMode::AsicSolo => format!("ASIC solo · {network} · BCH"),
        // Named by what runs.
        SavedMode::AsicJoin
            if settings.p2pool.is_some() || choices.is_some_and(|choices| choices.own_p2pool) =>
        {
            format!("ASIC at your P2Pool v2 · {network} · BCH")
        }
        SavedMode::AsicJoin => format!("ASIC at a pool · {network} · BCH"),
        SavedMode::AsicPool => format!(
            "{} · {network} · BCH{fee}",
            match &settings.p2pool {
                Some(p2pool) if p2pool.standalone => PoolMode::NonCustodial,
                Some(_) => PoolMode::P2PoolV2,
                None => PoolMode::PublicSolo,
            }
            .name()
        ),
        SavedMode::GpuPool => {
            format!("Public Solo Endpoint for GPU rigs · {network} · {token}{fee}")
        }
    }
}

const PROFILES_TITLE: &str = "Mining profiles";

/// The saved profiles, then "+ New profile" and a note.
fn profile_items(state: &SetupFlow) -> Vec<SetupItem> {
    let count = state.profiles.profiles.len();
    let mut items: Vec<SetupItem> = state
        .profiles
        .profiles
        .iter()
        .enumerate()
        .map(|(index, profile)| {
            let settings = &profile.settings;
            let network = settings
                .network
                .as_deref()
                .and_then(|value| MiningNetwork::parse(value).ok())
                .unwrap_or(MiningNetwork::Mainnet);
            let device = state.profile_gpus(settings);
            SetupItem::new(
                Target::Profile(index),
                ItemKind::Choice,
                profile.name.clone(),
                state.profile_selected == index,
            )
            .with_value(vec![Piece::dim(profile_summary(
                settings,
                network,
                &device,
                state.saved_choices.get(&profile.name),
            ))])
        })
        .collect();
    items.push(SetupItem::new(
        Target::Profile(count),
        ItemKind::Choice,
        "+ New profile",
        state.profile_selected == count,
    ));
    items.push(SetupItem::info(Vec::new()));
    items.push(SetupItem::info(vec![Piece::dim(
        "A saved profile opens Settings with Start selected; one more Enter mines.",
    )]));
    items
}

fn render_setup_profiles(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let count = state.profiles.profiles.len();
    let lines = profile_items(state)
        .into_iter()
        .map(|item| match item.target {
            Target::Profile(index) if index < count => {
                let name = if item.selected && state.editing == Some(TextField::ProfileRename) {
                    format!("{}_", state.text_input)
                } else {
                    item.label.clone()
                };
                item_line(
                    format!("{} {name:<18} ", selection_marker(item.selected)),
                    item,
                )
            }
            Target::Profile(_) => Line::from(format!(
                "{} {}",
                selection_marker(item.selected),
                item.label
            )),
            _ => line(item.value),
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(format!(" {PROFILES_TITLE} "))
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

const HARDWARE_TITLE: &str = "What do you want to do?";

/// GPU mining, ASIC mining or running a pool.
fn hardware_items(state: &SetupFlow) -> Vec<SetupItem> {
    // Running a pool for other miners is a choice of its own.
    let choice = |mode: MiningMode, name: &str, what: &str| {
        SetupItem::new(
            Target::Mode(mode),
            ItemKind::Choice,
            name,
            state.mode == mode,
        )
        .with_value(vec![Piece::dim(what)])
    };
    vec![
        choice(
            MiningMode::Gpu,
            "GPU mining",
            "your GPUs; one PC or a farm of rigs (HiveOS, mmpOS, RaveOS, SimpleMining OS, ...)",
        ),
        choice(
            MiningMode::Asic,
            "ASIC mining",
            "your devices: solo on your node, or join a pool",
        ),
        choice(
            MiningMode::Pool,
            "Run a pool",
            "let other miners mine on your server",
        ),
        SetupItem::info(Vec::new()),
        SetupItem::info(vec![Piece::dim(
            "This choice changes the screens after it.",
        )]),
    ]
}

fn render_setup_hardware(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let lines = hardware_items(state)
        .into_iter()
        .map(|item| match item.kind {
            ItemKind::Info => line(item.value),
            _ => item_line(
                format!("{} {:<14}", selection_marker(item.selected), item.label),
                item,
            ),
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .title(format!(" {HARDWARE_TITLE} "))
                .borders(Borders::ALL),
        ),
        area,
    );
}

const NETWORK_TITLE: &str = "Bitcoin Cash network";

/// Mainnet or Chipnet.
fn network_items(state: &SetupFlow) -> Vec<SetupItem> {
    let choice = |network: MiningNetwork, name: &str| {
        SetupItem::new(
            Target::Network(network),
            ItemKind::Choice,
            name,
            state.config.network == network,
        )
    };
    vec![
        choice(MiningNetwork::Mainnet, "Mainnet"),
        choice(MiningNetwork::Chipnet, "Chipnet").with_value(vec![Piece::dim("(test network)")]),
        SetupItem::info(Vec::new()),
        SetupItem::info(vec![Piece::dim(
            "Sets the tokens, the server list, the address prefix and the donation addresses.",
        )]),
    ]
}

fn render_setup_network(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let lines = network_items(state)
        .into_iter()
        .map(|item| match item.kind {
            ItemKind::Info => line(item.value),
            _ if item.value.is_empty() => Line::from(format!(
                "{} {}",
                selection_marker(item.selected),
                item.label
            )),
            _ => item_line(
                format!("{} {} ", selection_marker(item.selected), item.label),
                item,
            ),
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .title(format!(" {NETWORK_TITLE} "))
                .borders(Borders::ALL),
        ),
        area,
    );
}

/// The token list's title for the chosen hardware.
fn token_title(state: &SetupFlow) -> &'static str {
    match state.mode {
        MiningMode::Gpu => "GPU tokens",
        MiningMode::Asic => "ASIC targets",
        MiningMode::Pool => "What will miners mine?",
    }
}

/// What the GPU token list's search box says.
const TOKEN_SEARCH_HINT: &str =
    "Use arrows to choose, or type a token name, category ID or covenant.";

/// What to mine: a pool's miners, an ASIC's target, or the GPU tokens the
/// search matches with ELECTRIC and the hash split.
fn token_items(state: &SetupFlow) -> Vec<SetupItem> {
    if state.mode == MiningMode::Pool {
        let choice = |index: usize, what: &str| {
            SetupItem::new(
                Target::Pool(index),
                ItemKind::Choice,
                POOL_TARGETS[index],
                state.pool_target == index,
            )
            .with_value(vec![Piece::dim(what)])
        };
        return vec![
            choice(
                0,
                "Public Solo Endpoint, Non-custodial Pool or P2Pool v2: BCH for SHA-256 ASICs \
                 over SV1 and SV2.",
            ),
            choice(
                1,
                "Public Solo Endpoint for GPU rigs: PHOTON and other GPU tokens, each rig's \
                 wins claimed to its own address.",
            ),
        ];
    }
    if state.mode == MiningMode::Asic {
        // BCH mining works today; only P2Pool v2 is "coming
        // soon", and ASIC-exclusive tokens are not supported yet.
        let choice = |index: usize, what: &str| {
            SetupItem::new(
                Target::Asic(index),
                ItemKind::Choice,
                ASIC_TARGETS[index],
                state.asic_target == index,
            )
            .with_value(vec![Piece::dim(what)])
        };
        // The network's ASIC-exclusive tokens, or none.
        let available = match (state.asic_tokens)(state.config.network).as_slice() {
            [] => Piece::warn(format!(
                "    None is deployed on {} yet.",
                network_label(state.config.network)
            )),
            tokens => Piece::dim(format!(
                "    {} available: {}",
                tokens.len(),
                tokens
                    .iter()
                    .map(|token| token.name)
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
        };
        return vec![
            choice(
                0,
                "Mines BCH and adds every merge-mined CashToken automatically as each is supported.",
            ),
            choice(
                1,
                "Your ASICs mine one token instead of BCH. No BCH node needed.",
            ),
            SetupItem::info(vec![available]),
        ];
    }
    let token = |index: usize, name: &str| {
        SetupItem::new(
            Target::Token(index),
            ItemKind::Choice,
            name,
            state.token_selected == index,
        )
        .with_value(vec![Piece::plain("GPU  available")])
    };
    let matches = state.matching_tokens();
    let mut items = matches
        .iter()
        .enumerate()
        .map(|(index, matched)| token(index, matched.as_str()))
        .collect::<Vec<_>>();
    if state.electric_listed() {
        items.push(token(matches.len(), "ELECTRIC"));
    }
    if state.split_listed() {
        let index = state.split_index();
        items.push(
            SetupItem::new(
                Target::Token(index),
                ItemKind::Choice,
                "Hash split",
                state.token_selected == index,
            )
            .with_value(vec![
                Piece::plain("GPU  "),
                Piece::dim(format!(
                    "share the GPUs between {}",
                    crate::hash_split::SplitToken::available(state.config.network)
                        .iter()
                        .map(|token| token.name())
                        .collect::<Vec<_>>()
                        .join(" and ")
                )),
            ]),
        );
    }
    if items.is_empty() {
        items.push(SetupItem::info(vec![Piece::plain("No matching token")]));
    }
    items
}

fn render_setup_token(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let mut lines = Vec::new();
    for item in token_items(state) {
        let marker = selection_marker(item.selected);
        match item.kind {
            ItemKind::Info => lines.push(line(item.value)),
            // A pool's or an ASIC's choice, its description under it.
            _ if state.mode != MiningMode::Gpu => {
                lines.push(Line::from(format!("{marker} {}", item.label)));
                let mut what = item.value;
                if let Some(first) = what.first_mut() {
                    first.text.insert_str(0, "    ");
                }
                lines.push(line(what));
            }
            _ => lines.push(item_line(format!("{marker} {}  ", item.label), item)),
        }
    }
    if state.mode == MiningMode::Gpu {
        lines.extend([
            Line::from(""),
            Line::from(format!("Search: {}", state.token_input)),
            Line::from(dim(TOKEN_SEARCH_HINT)),
        ]);
    }
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(format!(" {} ", token_title(state)))
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// What Start says for the chosen hardware.
fn start_label(state: &SetupFlow) -> Piece {
    match state.mode {
        MiningMode::Gpu => Piece::good("Start mining"),
        MiningMode::Asic if state.asic_target == 0 => Piece::good("Start the BCH ASIC server"),
        // A token instead of BCH.
        MiningMode::Asic if state.chosen_asic_token().is_some() => {
            Piece::good("Start the ASIC token server")
        }
        MiningMode::Asic => Piece::dim("Start (no ASIC-exclusive token is deployed yet)"),
        // Other people's rigs each keep their own wins.
        MiningMode::Pool if state.pool_target == 1 => {
            Piece::good("Start the Public Solo Endpoint for GPU rigs")
        }
        // Named as the mode.
        MiningMode::Pool => Piece::good(state.pool_mode.start()),
    }
}

/// How a settings row changes: the keys the terminal takes on it.
fn settings_kind(state: &SetupFlow, row: SettingsRow) -> ItemKind {
    match row {
        SettingsRow::Start => ItemKind::Start,
        SettingsRow::Token | SettingsRow::Fulcrum | SettingsRow::Node => ItemKind::Action,
        SettingsRow::Gpu => ItemKind::Cycle {
            enter: Some("List"),
        },
        SettingsRow::StartDifficulty | SettingsRow::NodeZmq | SettingsRow::RigPort => {
            ItemKind::Cycle {
                enter: Some("Edit"),
            }
        }
        // The join adapter's SV2 door: < > open and close it, Enter
        // edits its port.
        SettingsRow::Sv2Port if state.joins_remote_pool() => ItemKind::Cycle {
            enter: Some("Edit"),
        },
        SettingsRow::Advanced => ItemKind::Toggle {
            on: state.advanced_open,
        },
        // A click opens an unopened donation row, as Enter does.
        SettingsRow::Donation | SettingsRow::TokenDonation if !state.donation_shown => {
            ItemKind::Action
        }
        SettingsRow::Donation | SettingsRow::TokenDonation => ItemKind::Cycle {
            enter: Some("Hide"),
        },
        SettingsRow::Templates => ItemKind::Toggle {
            on: state.template_port.is_some(),
        },
        SettingsRow::RigsOnly => ItemKind::Toggle {
            on: state.rigs_only,
        },
        SettingsRow::Network
        | SettingsRow::AsicTarget
        | SettingsRow::Mining
        | SettingsRow::PoolKind
        | SettingsRow::PoolMode
        | SettingsRow::PoolFee
        | SettingsRow::FeeFrom
        | SettingsRow::P2PoolDonation
        | SettingsRow::JobDeclaration
        | SettingsRow::AcceptJd
        | SettingsRow::AsicToken
        | SettingsRow::Intensity
        | SettingsRow::AutoUpdate
        | SettingsRow::Share(_) => ItemKind::Cycle { enter: None },
        SettingsRow::PoolAddress
        | SettingsRow::PoolKey
        | SettingsRow::P2PoolApi
        | SettingsRow::VerifyNode
        | SettingsRow::P2PoolScreens
        | SettingsRow::FeeAddress
        | SettingsRow::PoolName
        | SettingsRow::Sv1Port
        | SettingsRow::Sv2Port
        | SettingsRow::Backups
        | SettingsRow::PoolUser
        | SettingsRow::FallbackPools
        | SettingsRow::Peers
        | SettingsRow::NodeP2p
        | SettingsRow::RigName
        | SettingsRow::Address
        | SettingsRow::ProfileName => ItemKind::Text,
    }
}

/// A settings row's name, value and key hint.
fn settings_line(state: &SetupFlow, row: SettingsRow) -> (&'static str, Piece, &'static str) {
    let network = state.config.network;
    let label = network_label(network);
    // The server runs its own P2Pool.
    let p2pool = state.runs_p2pool();
    match row {
        SettingsRow::Donation | SettingsRow::TokenDonation if !state.donation_shown => (
            if p2pool && row == SettingsRow::Donation {
                "Pickaxe donation"
            } else {
                "Donation"
            },
            Piece::plain("▸"),
            "[Enter]",
        ),
        SettingsRow::Network => (
            "Network",
            Piece::plain(network_label(state.config.network)),
            "[Enter] or < > change",
        ),
        SettingsRow::Token => (
            "Token",
            Piece::plain(if state.split {
                "Hash split".to_owned()
            } else if state.electric {
                "ELECTRIC".to_owned()
            } else {
                state.config.token.as_str().to_owned()
            }),
            "[Enter] change",
        ),
        SettingsRow::Gpu => {
            let gpus = state.chosen_gpus();
            let value = match gpus.as_slice() {
                [gpu] => format!(
                    "{}:{}  {} {}",
                    gpu.backend.as_str().to_ascii_uppercase(),
                    gpu.index,
                    gpu.vendor,
                    gpu.name
                ),
                gpus => format!(
                    "{} GPUs: {}",
                    gpus.len(),
                    gpus.iter()
                        .map(|gpu| gpu.name.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                ),
            };
            ("GPU", Piece::plain(value), "< >  [Enter] list")
        }
        SettingsRow::AsicTarget => (
            "ASIC target",
            Piece::plain(ASIC_TARGETS[state.asic_target].to_owned()),
            "< >",
        ),
        // The token and its donation.
        SettingsRow::AsicToken => (
            "Token",
            match state.chosen_asic_token() {
                None => Piece::dim(format!("none deployed on {label} yet")),
                Some(token) if token.fixed_version => Piece::plain(format!(
                    "{}: keeps the block version fixed, so Bitaxe and most newer ASICs \
                         cannot mine it at full speed",
                    token.name
                )),
                Some(token) => Piece::plain(token.name.to_owned()),
            },
            "< >",
        ),
        SettingsRow::TokenDonation => (
            "Donation",
            match state.token_donation_terms() {
                None => Piece::dim("▾ the token's own, by default"),
                Some((name, donation, default)) => Piece::plain(format!(
                    "▾ {donation} of {name} mining work (default {default})"
                )),
            },
            "< >  0.5% steps  [Enter] close",
        ),
        // The GPU farm's and pool's rigs, and a rig.
        SettingsRow::RigPort => (
            "Rig port",
            match (state.mode, state.rig_port) {
                _ if state.editing == Some(TextField::RigPort) => {
                    Piece::plain(format!("{}_", state.text_input))
                }
                (MiningMode::Gpu, None) => Piece::dim("off; only this PC mines"),
                (MiningMode::Gpu, Some(port)) => Piece::plain(format!(
                    "on, port {port}: your rigs join this PC (Connection info shows how)"
                )),
                (_, port) => Piece::plain(format!(
                    "{}: other people's rigs join the pool here",
                    port.unwrap_or(DEFAULT_RIG_PORT)
                )),
            },
            "< > [Enter]",
        ),
        SettingsRow::RigsOnly => (
            "This PC",
            Piece::plain(if state.rigs_only {
                "only the rigs mine (no GPU used here)"
            } else {
                "mines with its GPUs too"
            }),
            "< > [Enter]",
        ),
        SettingsRow::AutoUpdate => (
            "Pickaxe updates",
            Piece::plain(crate::update::settings().describe()),
            "< >",
        ),
        SettingsRow::RigName => (
            "Rig name",
            edit_value(
                state,
                TextField::RigName,
                &state.rig_name,
                "this computer's name (default)",
            ),
            "[Enter]",
        ),
        SettingsRow::Mining => (
            "Mining",
            Piece::plain(match (state.mode, state.gpu_join, state.asic_mining) {
                (MiningMode::Gpu, false, _) => "Solo (claims to your address)",
                (MiningMode::Gpu, true, _) => {
                    "Join a GPU pool or farm (rigs on HiveOS, mmpOS, RaveOS, ...)"
                }
                // The owner's names; the hint line under
                // the row says what differs.
                (_, _, AsicMining::Solo) => "Solo",
                (_, _, AsicMining::JoinPool) => "Join a pool",
            }),
            "< >",
        ),
        // P2Pool is ready to join or run for ASICs.
        SettingsRow::PoolKind => (
            "Pool type",
            Piece::plain(match state.pool_kind {
                PoolKind::Normal => "Normal pool",
                PoolKind::P2PoolV2 => "P2Pool",
            }),
            "< >",
        ),
        // What an ASIC pool runs.
        SettingsRow::PoolMode => ("Mode", Piece::plain(state.pool_mode.name()), "< >"),
        SettingsRow::PoolAddress => (
            "Pool",
            edit_value(
                state,
                TextField::PoolAddress,
                &state.join_address,
                "HOST:PORT, or paste stratum2+tcp://HOST:PORT/KEY",
            ),
            "[Enter]",
        ),
        SettingsRow::P2PoolApi => (
            "P2Pool preparation",
            edit_value(
                state,
                TextField::P2PoolApi,
                &state.p2pool_prepare_api,
                "HTTPS URL of the node's /jd_prepare",
            ),
            "[Enter]",
        ),
        SettingsRow::VerifyNode => (
            "Verifying node",
            edit_value(
                state,
                TextField::VerifyNode,
                &state.jd_verify_node,
                "off; or the pool's second node, stratum2+tcp://HOST:PORT/KEY",
            ),
            "[Enter]",
        ),
        SettingsRow::P2PoolScreens => (
            "P2Pool API",
            edit_value(
                state,
                TextField::P2PoolScreens,
                &state.p2pool_api,
                "port 46884 on the node's host; or http://HOST:PORT",
            ),
            "[Enter]",
        ),
        SettingsRow::PoolKey => (
            "Pool key",
            edit_value(
                state,
                TextField::PoolKey,
                &state.join_key,
                "the authority key the pool publishes",
            ),
            "[Enter]",
        ),
        SettingsRow::PoolFee if p2pool => (
            "Pool fee",
            Piece::plain(format!(
                "{} of each block, in its coinbase, after the donations",
                state.pool_fee
            )),
            "< >  at most 10%",
        ),
        SettingsRow::PoolFee => (
            "Pool fee",
            Piece::plain(if state.pool_target == 1 {
                format!(
                    "{} of each rig's mining time, after the donation",
                    state.pool_fee
                )
            } else {
                format!("{} after the donation", state.pool_fee)
            }),
            "< >",
        ),
        SettingsRow::FeeFrom => (
            "Fee from",
            Piece::plain(match state.pool_fee_mode {
                crate::donation::bch::FeeMode::Coinbase => "Coinbase",
                crate::donation::bch::FeeMode::Work => "Mining work",
                crate::donation::bch::FeeMode::Both => "Both (1/3 work, 2/3 coinbase)",
            }),
            "< >",
        ),
        SettingsRow::PoolName if p2pool => (
            "Pool name",
            edit_value(
                state,
                TextField::PoolName,
                &state.pool_tag,
                "The pool signature of P2Pool in your blocks, such as MyPool",
            ),
            "[Enter]  P2Pool cuts it to fit its tag",
        ),
        SettingsRow::PoolName => (
            "Pool name",
            edit_value(
                state,
                TextField::PoolName,
                &state.pool_tag,
                "written into your blocks, such as /MyPool/",
            ),
            "[Enter]  cut to 20 characters",
        ),
        SettingsRow::FeeAddress => (
            "Fee address",
            edit_value(
                state,
                TextField::FeeAddress,
                &state.pool_fee_address,
                if state.pool_target == 1 {
                    "your payout address; a q address"
                } else {
                    "your payout address; q or p (multisig)"
                },
            ),
            "[Enter]",
        ),
        SettingsRow::Address => (
            "Address",
            edit_value(
                state,
                TextField::Address,
                &state.config.payout_address,
                &format!("type your {label} payout address"),
            ),
            "[Enter]",
        ),
        SettingsRow::Intensity => {
            let filled = usize::from(state.config.intensity / 10);
            (
                "Intensity",
                Piece::plain(format!(
                    "{}{} {:>3}%",
                    "█".repeat(filled),
                    "░".repeat(10 - filled),
                    state.config.intensity
                )),
                "< >",
            )
        }
        // One block a 5% step.
        SettingsRow::Share(index) => {
            let (token, share) = state
                .shares()
                .at(usize::from(index))
                .unwrap_or((crate::hash_split::SplitToken::Electric, 0));
            let filled = usize::from(share / crate::hash_split::STEP);
            (
                token.name(),
                Piece::plain(format!(
                    "{}{} {:>3}%",
                    "█".repeat(filled),
                    "░".repeat(20 - filled),
                    share
                )),
                if state.share_editing && state.current_row() == row {
                    "< >  5% steps · [Enter] done"
                } else {
                    "[Enter] change"
                },
            )
        }
        // With this computer's Fulcrum server
        // when the session tries it before the built-in ones.
        SettingsRow::Fulcrum => ("Fulcrum", Piece::plain(state.fulcrum_row()), "[Enter]"),
        // GPU mining takes its token jobs from a saved
        // node first, and from the Fulcrum servers without one.
        // Or from this computer's synced node,
        // which the row names.
        SettingsRow::Node => ("BCH node", Piece::plain(state.node_row()), "[Enter]"),
        // The Advanced section.
        SettingsRow::Advanced => (
            "Advanced",
            Piece::plain(if state.advanced_open {
                "▾ ports, start difficulty and more".to_owned()
            } else {
                "▸ ports, start difficulty and more".to_owned()
            }),
            "[Enter] < >",
        ),
        // With P2Pool, the Pickaxe donation is mined as
        // work, apart from P2Pool's own donation.
        SettingsRow::Donation if p2pool => (
            "Pickaxe donation",
            Piece::plain(format!(
                "▾ {} of each miner's work, mined for Pickaxe (your server's rate)",
                state.config.bch_donation
            )),
            "< >  1% to 100%  [Enter] close",
        ),
        SettingsRow::P2PoolDonation => (
            "P2Pool donation",
            Piece::plain(format!(
                "{} of each block, to the P2Pool project (P2Pool's own; default 1%)",
                state.p2pool_donation()
            )),
            "< >  0% to 10%, 0.5% steps",
        ),
        SettingsRow::Peers => {
            let seeds = match p2pool_seed_count(network) {
                0 => "no seeds yet".to_owned(),
                1 => "1 seed".to_owned(),
                count => format!("{count} seeds"),
            };
            (
                "Peers",
                match state.p2pool_peers.len() {
                    _ if state.editing == Some(TextField::Peers) => {
                        Piece::plain(format!("{}_", state.text_input))
                    }
                    0 => Piece::dim(format!(
                        "none of yours · {seeds}; add /ip4/HOST/tcp/PORT lines to link"
                    )),
                    count => Piece::plain(format!(
                        "{count} of yours · {seeds}; P2Pool dials them at each start"
                    )),
                },
                "[Enter]  P2P addresses",
            )
        }
        SettingsRow::NodeP2p => (
            "Node P2P",
            match (&state.config.p2pool.node_p2p, state.default_node_p2p()) {
                _ if state.editing == Some(TextField::NodeP2p) => {
                    Piece::plain(format!("{}_", state.text_input))
                }
                (Some(address), _) => Piece::plain(format!(
                    "{address}: P2Pool hears of new blocks on your node's P2P port"
                )),
                (None, Some(default)) => Piece::dim(format!(
                    "{default} (your node's host; default): P2Pool hears of new blocks there"
                )),
                (None, None) => Piece::warn("unknown; enter your node's P2P address"),
            },
            "[Enter]  HOST:PORT",
        ),
        SettingsRow::Donation => {
            let (work, reward) = state.config.bch_donation.shares();
            (
                "Donation",
                Piece::plain(format!(
                    "▾ {} of BCH and merge-mined CashTokens ({reward} of rewards and wins · \
                         {work} of work)",
                    state.config.bch_donation
                )),
                "< >  1% to 100%  [Enter] close",
            )
        }
        SettingsRow::StartDifficulty => (
            "Start diff.",
            match state.start_difficulty {
                _ if state.editing == Some(TextField::StartDifficulty) => {
                    Piece::plain(format!("{}_", state.text_input))
                }
                None => Piece::plain(format!(
                    "{} (default; vardiff adjusts each device)",
                    group_digits(DEFAULT_START_DIFFICULTY)
                )),
                Some(difficulty) => Piece::plain(group_digits(difficulty)),
            },
            "< > halves or doubles  [Enter]",
        ),
        SettingsRow::Sv1Port => (
            "SV1 port",
            edit_value(state, TextField::Sv1Port, &state.sv1_port.to_string(), ""),
            "[Enter]  most ASIC firmware",
        ),
        // The join adapter's SV2 door, and its port.
        SettingsRow::Sv2Port if state.joins_remote_pool() => (
            "SV2 door",
            if state.editing == Some(TextField::Sv2Port) {
                Piece::plain(format!("{}_", state.text_input))
            } else if state.sv2_door {
                Piece::plain(format!(
                    "on, port {}: SV2 devices connect here to mine at the pool",
                    state.sv2_port
                ))
            } else {
                Piece::dim("off; SV2 devices do not connect here (SV1 devices still do)".to_owned())
            },
            "< > [Enter]",
        ),
        SettingsRow::Sv2Port => (
            "SV2 port",
            edit_value(state, TextField::Sv2Port, &state.sv2_port.to_string(), ""),
            "[Enter]",
        ),
        // Template Distribution, off by default.
        SettingsRow::Templates => (
            "Serve templates",
            match state.template_port {
                None => Piece::dim("off; SV2 pools and P2Pool can take this node's templates"),
                Some(port) => Piece::plain(format!(
                    "on, port {port}: SV2 pools and P2Pool take this node's templates"
                )),
            },
            "< > [Enter]",
        ),
        // The node's ZMQ block notices.
        SettingsRow::NodeZmq => (
            "Block notices",
            match state.node_zmq.as_str() {
                _ if state.editing == Some(TextField::NodeZmq) => {
                    Piece::plain(format!("{}_", state.text_input))
                }
                "" => Piece::dim("from bitcoin.conf (zmqpubhashblock) for a node on this PC"),
                // Knuth and other nodes without ZMQ.
                "off" if p2pool => {
                    Piece::dim("off; P2Pool hears of new blocks on your node's P2P port")
                }
                "off" => Piece::dim("off; the server asks the node for new blocks"),
                url => Piece::plain(format!("{url}: new blocks reach devices at once")),
            },
            "< > [Enter]",
        ),
        SettingsRow::Backups => (
            if state.mode == MiningMode::Gpu {
                "Backups"
            } else {
                "Backup pools"
            },
            match state.backups.len() {
                _ if state.editing == Some(TextField::Backups) => {
                    Piece::plain(format!("{}_", state.text_input))
                }
                // A GPU rig's backups are coordinators.
                0 if state.mode == MiningMode::Gpu => Piece::dim(
                    "no backup coordinators; paste stratum2+tcp://HOST:3340/KEY lines".to_owned(),
                ),
                0 => Piece::dim("none; paste stratum2+tcp://HOST:PORT/KEY lines".to_owned()),
                count if state.mode == MiningMode::Gpu => Piece::plain(format!(
                    "{count} backup coordinators, used in order when the coordinator fails"
                )),
                count => Piece::plain(format!("{count}, used in order when the pool fails")),
            },
            "[Enter]",
        ),
        SettingsRow::PoolUser => (
            "Pool username",
            edit_value(
                state,
                TextField::PoolUser,
                &state.pool_user,
                "your payout address (default)",
            ),
            "[Enter]",
        ),
        // With P2Pool, your node's templates mean your own
        // P2Pool node run with it.
        SettingsRow::JobDeclaration if state.pool_kind == PoolKind::P2PoolV2 => (
            "Your templates",
            if state.own_p2pool {
                // Named P2Pool v2.
                Piece::plain("your node's: Pickaxe runs your own P2Pool v2 node with it")
            } else if state.job_declaration.is_some() {
                Piece::plain("public P2Pool; your node's templates required (SV2)")
            } else {
                Piece::dim("off; join a P2Pool node, which builds the jobs")
            },
            "< >",
        ),
        // Job Declaration, accepting it, and fallback pools;
        // all off by default.
        SettingsRow::JobDeclaration => (
            "Your templates",
            match state.job_declaration {
                None => Piece::dim("off; devices mine the pool's own jobs"),
                Some(crate::config::SavedDeclaration::Full) => Piece::plain(
                    "full template: your node's templates, declared with their transactions",
                ),
                Some(crate::config::SavedDeclaration::Coinbase) => {
                    Piece::plain("coinbase only: your node's templates; the pool sees the coinbase")
                }
                Some(crate::config::SavedDeclaration::FullRequired) => Piece::plain(
                    "full template required: wait or try another pool; never use pool templates",
                ),
                Some(crate::config::SavedDeclaration::CoinbaseRequired) => Piece::plain(
                    "coinbase only required: wait or try another pool; never use pool templates",
                ),
            },
            "< > [Enter]  a Pickaxe pool",
        ),
        SettingsRow::AcceptJd => (
            "Miner templates",
            match state.accept_jd {
                None => Piece::dim("off; miners mine your node's templates"),
                Some(crate::config::SavedAccept::Both) => Piece::plain(
                    "full template and coinbase only: miners may mine their own node's templates",
                ),
                Some(crate::config::SavedAccept::Full) => {
                    Piece::plain("full template only: your node checks each miner's template")
                }
                Some(crate::config::SavedAccept::Coinbase) => {
                    Piece::plain("coinbase only: miners' own nodes submit their blocks")
                }
            },
            "< > [Enter]",
        ),
        SettingsRow::FallbackPools => (
            "Fallback pools",
            match state.fallback_pools.len() {
                _ if state.editing == Some(TextField::FallbackPools) => {
                    Piece::plain(format!("{}_", state.text_input))
                }
                0 => Piece::dim("none; paste stratum2+tcp://HOST:PORT/KEY lines".to_owned()),
                count if p2pool => {
                    Piece::plain(format!("{count}, used in order while P2Pool is down"))
                }
                count => Piece::plain(format!(
                    "{count}, used in order while your node gives no work"
                )),
            },
            "[Enter]",
        ),
        SettingsRow::ProfileName => (
            "Profile name",
            edit_value(
                state,
                TextField::ProfileName,
                &state.profile_name_input,
                "random name if blank",
            ),
            "[Enter]",
        ),
        SettingsRow::Start => ("", start_label(state), ""),
    }
}

/// The settings page: its rows, the split's total under its last share,
/// then a note.
fn settings_items(state: &SetupFlow) -> Vec<SetupItem> {
    let mut items = Vec::new();
    for (index, row) in state.settings_rows().into_iter().enumerate() {
        let (name, value, hint) = settings_line(state, row);
        items.push(
            SetupItem::new(
                Target::Row(index),
                settings_kind(state, row),
                name,
                state.settings_row == index,
            )
            .with_value(vec![value])
            .with_hint(hint),
        );
        // What each choice means, under its row.
        if let Some(hint) = choice_hint(state, row) {
            items.push(SetupItem::info(vec![Piece::dim(format!(
                "                {hint}"
            ))]));
        }
        // The split's total under its last share.
        if let SettingsRow::Share(index) = row {
            let shares = state.shares();
            if usize::from(index) + 1 == shares.len() {
                let total = shares.total();
                items.push(SetupItem::info(vec![Piece::dim(format!(
                    "                {total}% of the GPUs' time in all · {}% idle",
                    100 - total
                ))]));
            }
        }
    }
    items.push(SetupItem::info(Vec::new()));
    // P2Pool's startup check takes BCHN alone for now.
    if let Some(client) = state
        .runs_p2pool()
        .then(|| state.p2pool_refused_node())
        .flatten()
    {
        items.push(SetupItem::info(vec![Piece::warn(format!(
            "P2Pool itself needs Bitcoin Cash Node for now: its startup check refuses {client}."
        ))]));
    }
    items.push(SetupItem::info(vec![Piece::dim(
        "Servers and nodes you add are saved once per network and shared by every profile.",
    )]));
    items
}

/// The line under an ASIC's Mining row or a pool's Mode
/// row that says what the choice means.
fn choice_hint(state: &SetupFlow, row: SettingsRow) -> Option<&'static str> {
    match row {
        SettingsRow::PoolMode => Some(state.pool_mode.hint()),
        SettingsRow::Mining if state.mode == MiningMode::Asic => Some(match state.asic_mining {
            AsicMining::Solo => "your blocks pay you, from your own BCH node",
            AsicMining::JoinPool if state.runs_p2pool() => {
                "your own P2Pool v2 node, linked with other P2Pool servers"
            }
            AsicMining::JoinPool => "mining at someone else's server",
        }),
        _ => None,
    }
}

fn render_setup_settings(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let mut lines = Vec::new();
    for item in settings_items(state) {
        let marker = selection_marker(item.selected);
        match item.kind {
            ItemKind::Info => lines.push(line(item.value)),
            ItemKind::Start => {
                lines.push(Line::from(""));
                lines.push(item_line(format!("{marker} "), item));
            }
            _ => {
                let hint = dim(item.hint.clone());
                // A space always follows the label, however long.
                let mut row = item_line(format!("{marker} {:<14} ", item.label), item);
                row.spans.extend([Span::raw("   "), hint]);
                lines.push(row);
            }
        }
    }
    let settings = Paragraph::new(lines)
        .block(Block::default().title(" Settings ").borders(Borders::ALL))
        .wrap(Wrap { trim: false });
    if !state.electric_in_use() {
        frame.render_widget(settings, area);
        return;
    }
    let columns = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Min(40),
            Constraint::Length(electric_pot_width(state)),
        ])
        .split(area);
    frame.render_widget(settings, columns[0]);
    frame.render_widget(render_electric_pot(state, columns[1]), columns[1]);
}

/// The fee pot panel's width: the QR code's, or the text's.
fn electric_pot_width(state: &SetupFlow) -> u16 {
    match &state.electric_pot {
        None => 34,
        Some((_, Err(_))) => 40,
        Some((_, Ok(pot))) if pot.checking => 42,
        Some((_, Ok(pot))) => {
            (pot.qr.first().map_or(0, |row| row.chars().count()) as u16).max(42) + 2
        }
    }
}

/// The pot's balance as one line.
fn pot_balance(state: &SetupFlow) -> Piece {
    match &state.pot_balance {
        None => Piece::dim("Reading its balance…"),
        Some(Ok((sats, 0))) => Piece::warn(format!("Balance: {sats} sats · pays no claim yet")),
        Some(Ok((sats, claims))) => Piece::good(format!(
            "Balance: {sats} sats · pays {claims} claim{}",
            if *claims == 1 { "" } else { "s" }
        )),
        Some(Err(error)) => Piece::dim(format!("Balance unread: {error}")),
    }
}

fn qr_line(row: &str, pad: usize) -> Line<'static> {
    Line::from(vec![
        Span::raw(" ".repeat(pad)),
        Span::styled(
            row.to_owned(),
            Style::default().fg(Color::White).bg(Color::Black),
        ),
    ])
}

const POT_TITLE: &str = "ELECTRIC fee pot";
const POT_FULL_TITLE: &str = "ELECTRIC fee pot · scan to fund · [F] or [Esc] back";

/// The fee pot full-screen's text, the two lines kept above a
/// QR code under them, and the pot; or why there is no pot to show yet.
#[allow(clippy::type_complexity)]
fn pot_full_text(
    state: &SetupFlow,
) -> Result<(&ElectricPot, Vec<Vec<Piece>>, Vec<Vec<Piece>>), String> {
    let pot = match &state.electric_pot {
        Some((_, Ok(pot))) if !pot.checking => pot,
        Some((_, Ok(_))) => return Err("Checking which fee pot mines…".into()),
        Some((_, Err(error))) => return Err(error.clone()),
        None => return Err("No fee pot yet: enter your payout address in the settings.".into()),
    };
    let text = vec![
        vec![pot_balance(state)],
        Vec::new(),
        vec![Piece::warn(pot.address.clone())],
        Vec::new(),
        vec![Piece::plain("Send plain BCH here from your wallet.")],
        vec![Piece::dim("It pays each claim's 1,000 sats and fee;")],
        vec![Piece::dim("the 1,000 sats come back with the tokens.")],
        Vec::new(),
        vec![Piece::plain(format!("Refund key: {}", pot.key.display()))],
        vec![Piece::dim("Back it up; only it can refund the pot.")],
    ];
    let head = vec![
        vec![pot_balance(state)],
        vec![Piece::warn(pot.address.clone())],
    ];
    Ok((pot, text, head))
}

/// The fee pot full-screen (F), over the whole terminal: its
/// balance, address and recovery key, and the largest whole QR code that
/// fits, beside the text when there is width and under it otherwise.
fn render_electric_pot_full(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let block = Block::default()
        .title(format!(" {POT_FULL_TITLE} "))
        .borders(Borders::ALL);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let (pot, text, head) = match pot_full_text(state) {
        Ok(full) => full,
        Err(message) => {
            frame.render_widget(
                Paragraph::new(vec![Line::from(message)]).wrap(Wrap { trim: false }),
                inner,
            );
            return;
        }
    };
    let text: Vec<Line<'static>> = text.into_iter().map(line).collect();
    let head: Vec<Line<'static>> = head.into_iter().map(line).collect();
    let head_rows: u16 = head
        .iter()
        .map(|line| {
            line.width()
                .max(1)
                .div_ceil(usize::from(inner.width.max(1))) as u16
        })
        .sum();
    let large = crate::electric::ui::qr_lines_large(&pot.address).unwrap_or_default();
    let size = |qr: &[String]| {
        (
            qr.first().map_or(0, |row| row.chars().count()) as u16,
            qr.len() as u16,
        )
    };
    // The text column beside the QR code; narrower than this, it goes under.
    const TEXT_WIDTH: u16 = 30;
    // Largest QR code first, beside the text and then under it.
    for qr in [&large, &pot.qr] {
        let (width, height) = size(qr);
        if qr.is_empty() {
            continue;
        }
        if height <= inner.height && width + 2 + TEXT_WIDTH <= inner.width {
            let columns = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Length(width + 2), Constraint::Min(TEXT_WIDTH)])
                .split(inner);
            let top = (inner.height - height) / 2;
            let mut lines = vec![Line::from(""); usize::from(top)];
            lines.extend(qr.iter().map(|row| qr_line(row, 1)));
            frame.render_widget(Paragraph::new(lines), columns[0]);
            frame.render_widget(Paragraph::new(text).wrap(Wrap { trim: false }), columns[1]);
            return;
        }
        if width <= inner.width && head_rows + height <= inner.height {
            let pad = usize::from((inner.width - width) / 2);
            let mut lines = head;
            lines.extend(qr.iter().map(|row| qr_line(row, pad)));
            frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
            return;
        }
    }
    let mut lines = text;
    lines.insert(
        1,
        Line::from(Span::styled(
            "Make the window larger to show the whole QR code.",
            Style::default().fg(Color::Yellow),
        )),
    );
    frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), inner);
}

/// ELECTRIC's fee pot panel: the lines above its QR code, the
/// pot to fund when there is one (its QR code goes there), and the lines
/// under it.
#[allow(clippy::type_complexity)]
fn pot_text(state: &SetupFlow) -> (Vec<Vec<Piece>>, Option<&ElectricPot>, Vec<Vec<Piece>>) {
    match &state.electric_pot {
        None => (
            vec![
                vec![Piece::plain("Enter your payout address.")],
                vec![Piece::dim("Pickaxe then makes your fee pot")],
                vec![Piece::dim("and shows it here to fund.")],
            ],
            None,
            Vec::new(),
        ),
        Some((_, Err(error))) => (vec![vec![Piece::plain(error.clone())]], None, Vec::new()),
        // No address to fund until it is known which pot mines.
        Some((_, Ok(pot))) if pot.checking => (
            vec![
                vec![Piece::plain("Checking which fee pot mines…")],
                vec![Piece::dim("A previous funded pot with this key")],
                vec![Piece::dim("is mined until it is migrated.")],
                vec![Piece::plain(format!("Refund key: {}", pot.key.display()))],
            ],
            None,
            Vec::new(),
        ),
        Some((_, Ok(pot))) => {
            let mut head = Vec::new();
            if pot.previous {
                head.extend([
                    vec![Piece::warn("Mining the previous funded pot")],
                    vec![Piece::warn("until it is migrated.")],
                    vec![Piece::dim("Refund it to fund the signed-claim pot.")],
                ]);
            }
            // What was read from the pot, first so it always shows.
            head.push(vec![pot_balance(state)]);
            head.extend([
                vec![Piece::warn(pot.address.clone())],
                vec![Piece::plain("Send plain BCH here from your wallet.")],
                vec![Piece::dim("It pays each claim's 1,000 sats and fee;")],
                vec![Piece::dim("the 1,000 sats come back with the tokens.")],
            ]);
            let tail = vec![
                vec![Piece::plain(format!("Refund key: {}", pot.key.display()))],
                vec![Piece::dim("Back it up; only it can refund the pot.")],
            ];
            (head, Some(pot), tail)
        }
    }
}

/// ELECTRIC's fee pot, to fund before mining starts: its
/// address, a QR code of it and where its recovery key is saved.
/// Its balance and address come first, and its QR code shows
/// only when it fits whole in `area`; otherwise F shows it full-screen.
fn render_electric_pot(state: &SetupFlow, area: Rect) -> Paragraph<'static> {
    let block = Block::default()
        .title(format!(" {POT_TITLE} "))
        .borders(Borders::ALL);
    let inner_width = usize::from(area.width.saturating_sub(2));
    let inner_height = usize::from(area.height.saturating_sub(2));
    let (head, pot, tail) = pot_text(state);
    let mut lines: Vec<Line<'static>> = head.into_iter().map(line).collect();
    if let Some(pot) = pot {
        let rows_before: usize = lines
            .iter()
            .map(|line| line.width().max(1).div_ceil(inner_width.max(1)))
            .sum();
        let qr_width = pot.qr.first().map_or(0, |row| row.chars().count());
        // The QR code only whole: a cut or wrapped one cannot be scanned.
        if !pot.qr.is_empty()
            && qr_width <= inner_width
            && rows_before + pot.qr.len() < inner_height
        {
            let pad = (inner_width - qr_width) / 2;
            lines.extend(pot.qr.iter().map(|row| qr_line(row, pad)));
        } else {
            lines.push(Line::from(Span::styled(
                "[F] shows the QR code full-screen",
                Style::default().fg(Color::Yellow),
            )));
        }
    }
    lines.extend(tail.into_iter().map(line));
    Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
}

/// An ELECTRIC fee pot as the setup shows it.
#[derive(Debug, Clone)]
struct ElectricPot {
    address: String,
    key: PathBuf,
    qr: Vec<String>,
    /// The signed-claim pot made for this payout.
    signed: String,
    /// The previous funded pot with the same key may be mined instead.
    fallback: bool,
    /// Its first read has not said which pot mines yet.
    checking: bool,
    /// The previous funded pot is shown, because mining uses it.
    previous: bool,
}

impl ElectricPot {
    /// Shows the pot a read found mining uses: the previous
    /// funded pot's address, or the signed-claim pot's (`None`).
    fn show(&mut self, previous: Option<String>) {
        self.previous = previous.is_some();
        let address = previous.unwrap_or_else(|| self.signed.clone());
        if address != self.address {
            self.qr = crate::electric::ui::qr_lines(&address).unwrap_or_default();
            self.address = address;
        }
    }
}

const GPUS_TITLE: &str = "GPUs";

/// The GPU list: one checkbox per GPU that can mine, then two notes.
fn gpu_items(state: &SetupFlow) -> Vec<SetupItem> {
    let mut items = state
        .devices
        .iter()
        .zip(&state.chosen)
        .enumerate()
        .map(|(index, (device, chosen))| {
            SetupItem::new(
                Target::Gpu(index),
                ItemKind::Toggle { on: *chosen },
                device.name.clone(),
                index == state.selected,
            )
            .with_value(vec![Piece::dim(format!(
                "{}:{} · {}",
                device.backend.as_str().to_ascii_uppercase(),
                device.index,
                if device.integrated {
                    "integrated"
                } else {
                    "discrete"
                }
            ))])
        })
        .collect::<Vec<_>>();
    items.extend([
        SetupItem::info(Vec::new()),
        SetupItem::info(vec![Piece::dim(
            "Every ticked GPU mines the same job for your address, so they never compete.",
        )]),
        SetupItem::info(vec![Piece::dim(
            "An integrated GPU shares the CPU's power and memory; it adds little on most PCs.",
        )]),
    ]);
    items
}

/// The GPU list: one checkbox per GPU that can mine.
fn render_setup_gpus(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let lines = gpu_items(state)
        .into_iter()
        .map(|item| match item.kind {
            ItemKind::Toggle { on } => item_line(
                format!(
                    "{} {} {:<40} ",
                    selection_marker(item.selected),
                    if on { "[x]" } else { "[ ]" },
                    item.label
                ),
                item,
            ),
            _ => line(item.value),
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(format!(" {GPUS_TITLE} "))
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The connection list's title: Fulcrum servers or BCH nodes, and the
/// network.
fn connections_title(state: &SetupFlow) -> String {
    format!(
        "{} · {} · shared by all profiles",
        match state.connection_kind {
            ConnectionKind::Fulcrum => "Fulcrum servers",
            ConnectionKind::Node => "BCH nodes",
        },
        network_label(state.config.network)
    )
}

/// The connection list's rows in the cursor's order, under a heading: the
/// saved servers or nodes, "+ add", the node on this PC, then what the
/// searches found that Enter adds.
fn connection_items(state: &SetupFlow) -> Vec<SetupItem> {
    let network = state.config.network;
    let saved = state.sources.list(network, state.connection_kind);
    let mut items = vec![SetupItem::info(vec![
        Piece::plain("Yours "),
        Piece::dim("(tried first, unless also built in):"),
    ])];
    for (index, entry) in saved.iter().enumerate() {
        let mut item = SetupItem::new(
            Target::Connection(index),
            ItemKind::Text,
            crate::node::redact_url(entry),
            state.connection_selected == index,
        );
        // What the check of a saved node found.
        if state.connection_kind == ConnectionKind::Node {
            item.value = vec![match state.node_checks.get(entry) {
                Some(check @ crate::node::NodeCheck::Ready { .. }) => Piece::plain(check.summary()),
                Some(check) => Piece::dim(check.summary()),
                None if state.node_checks_rx.is_some() => Piece::dim("checking…"),
                None => Piece::dim(""),
            }];
        }
        items.push(item);
    }
    items.push(SetupItem::new(
        Target::Connection(saved.len()),
        ItemKind::Text,
        match state.connection_kind {
            ConnectionKind::Fulcrum => "+ add server",
            ConnectionKind::Node => "+ add node",
        },
        state.connection_selected == saved.len(),
    ));
    if let Some(info) = state.local_node_offer() {
        items.push(
            SetupItem::new(
                Target::Connection(saved.len() + 1),
                ItemKind::Action,
                "Use the node on this PC",
                state.connection_selected == saved.len() + 1,
            )
            .with_value(vec![Piece::plain(info.summary())]),
        );
    }
    // What the searches found that Enter adds.
    let first_offer = saved.len() + 1 + usize::from(state.local_node_offer().is_some());
    for (position, (place, found)) in state.found_offers().iter().enumerate() {
        // The server the session tries unasked.
        let tried = if state.connection_kind == ConnectionKind::Fulcrum
            && state.fulcrum_used_here() == Some(found.url())
        {
            " · tried before the built-in ones"
        } else {
            ""
        };
        items.push(
            SetupItem::new(
                Target::Connection(first_offer + position),
                ItemKind::Action,
                format!("Add from {place}"),
                state.connection_selected == first_offer + position,
            )
            .with_value(vec![Piece::plain(format!("{}{tried}", found.summary()))]),
        );
    }
    items
}

/// What the field F or C opened on the connection list asks for.
fn edit_prompt(state: &SetupFlow) -> Option<String> {
    match state.editing {
        Some(TextField::Computer) => Some("Computer (name, .local name or address)".into()),
        Some(TextField::CookieFile) => state
            .selected_node_endpoint()
            .map(|(host, port)| format!("Cookie file for {host}:{port} (empty: none)")),
        _ => None,
    }
}

/// The connection list's notes under its rows: the built-in servers, or
/// what the check of this computer found and how to make a node answer;
/// and the searches.
fn connection_notes(state: &SetupFlow) -> Vec<Vec<Piece>> {
    let network = state.config.network;
    let mut lines = Vec::new();
    match state.connection_kind {
        ConnectionKind::Fulcrum => {
            lines.push(vec![
                Piece::plain("Built-in "),
                Piece::dim("(health-ranked once mining starts):"),
            ]);
            let builtin = match network {
                MiningNetwork::Mainnet => crate::protocol::FULCRUM_WSS_BOOTSTRAP,
                MiningNetwork::Chipnet => crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP,
            };
            for endpoint in builtin {
                lines.push(vec![Piece::dim(format!("  {endpoint}"))]);
            }
            // The searches.
            found_lines(state, &mut lines);
        }
        // What the check for a node on this computer found, then how to make
        // one answer: BCHN answers RPC with server=1, and with no rpcpassword
        // set Pickaxe logs in with its cookie.
        ConnectionKind::Node => {
            let local = crate::node::local_node_url(network).trim_start_matches("http://");
            match &state.local_node {
                LocalNodeCheck::Running(checked, _) if *checked == network => {
                    lines.push(vec![Piece::dim(format!(
                        "Looking for a BCH node on this PC ({local})..."
                    ))])
                }
                LocalNodeCheck::Done(checked, result, _) if *checked == network => match result {
                    crate::node::LocalNode::Found(info) if info.network() == Some(network) => {
                        if state.local_node_offer().is_none() {
                            lines.push(vec![Piece::dim(format!(
                                "On this PC: {} (saved)",
                                info.summary()
                            ))]);
                        }
                    }
                    crate::node::LocalNode::Found(_) => lines.push(vec![Piece::dim(format!(
                        "The node on this PC ({local}) is not on {}.",
                        network_label(network)
                    ))]),
                    crate::node::LocalNode::NeedsLogin => {
                        lines.push(vec![Piece::dim(format!(
                            "A BCH node answers on this PC ({local}) but wants its RPC login:"
                        ))]);
                        lines.push(vec![Piece::dim(format!(
                            "add it as http://USER:PASSWORD@{local}"
                        ))]);
                    }
                    crate::node::LocalNode::Missing => lines.push(vec![Piece::dim(format!(
                        "No BCH node answers on this PC ({local})."
                    ))]),
                },
                _ => {}
            }
            // The rest of this computer: nodes on other ports,
            // Fulcrum servers and ZMQ block notices.
            found_lines(state, &mut lines);
            // The node mining uses unasked, or
            // will once it is synced.
            if let Some(note) = state.node_here_note() {
                lines.push(vec![Piece::plain(note)]);
            }
            lines.push(vec![Piece::dim(
                "There are no public nodes: node RPC is private.",
            )]);
            lines.push(vec![Piece::dim(match network {
                MiningNetwork::Mainnet => {
                    "Bitcoin Cash Node on this PC answers with server=1 in bitcoin.conf; Pickaxe reads its cookie, so no password is needed."
                }
                MiningNetwork::Chipnet => {
                    "Bitcoin Cash Node on this PC answers with server=1 and chipnet=1 in bitcoin.conf; Pickaxe reads its cookie, so no password is needed."
                }
            })]);
            lines.push(vec![Piece::dim(
                "A node on another computer needs its RPC login: http://USER:PASSWORD@HOST:PORT.",
            )]);
        }
    }
    lines
}

fn render_setup_connections(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let saved = state
        .sources
        .list(state.config.network, state.connection_kind)
        .len();
    let mut lines = Vec::new();
    for item in connection_items(state) {
        let Target::Connection(index) = item.target else {
            lines.push(line(item.value));
            continue;
        };
        let marker = selection_marker(item.selected);
        let editing = item.selected && state.editing == Some(TextField::Connection);
        let typed = format!("{}_", state.text_input);
        if index < saved {
            let shown = if editing { typed } else { item.label.clone() };
            let mut spans = vec![Span::raw(format!("{marker} {shown}"))];
            if !item.value.is_empty() && !editing {
                spans.push(Span::raw("  "));
                spans.extend(item.value.into_iter().map(span));
            }
            lines.push(Line::from(spans));
        } else if index == saved {
            let shown = if editing { typed } else { item.label };
            lines.push(Line::from(format!("{marker} {shown}")));
        } else {
            lines.push(item_line(format!("{marker} {}: ", item.label), item));
        }
    }
    // The field F or C opened.
    if let Some(prompt) = edit_prompt(state) {
        lines.push(Line::from(format!("{prompt}: {}_", state.text_input)));
    }
    lines.push(Line::from(""));
    lines.extend(connection_notes(state).into_iter().map(line));
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(format!(" {} ", connections_title(state)))
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// The searches under way, and what they found that the list
/// cannot add: on the BCH node list everything else (a Fulcrum server, ZMQ,
/// a node on another chain or not answering), on the Fulcrum list a server
/// that is not a Fulcrum Pickaxe can use; nothing saved already.
fn found_lines(state: &SetupFlow, lines: &mut Vec<Vec<Piece>>) {
    use crate::node_find::Found;
    let node_list = state.connection_kind == ConnectionKind::Node;
    if state.finder.is_some() {
        lines.push(vec![Piece::dim(
            "Looking for other nodes and Fulcrum servers on this PC...",
        )]);
    }
    if let Some(search) = &state.finder_there {
        lines.push(vec![Piece::dim(format!(
            "Looking for nodes and Fulcrum servers on {}...",
            search.label
        ))]);
    }
    let saved = state
        .sources
        .list(state.config.network, state.connection_kind);
    let offers = state.found_offers();
    for (place, found) in state.found_everywhere() {
        let offered = offers.iter().any(|(_, offer)| std::ptr::eq(*offer, found));
        if offered || saved.iter().any(|url| same_endpoint(url, found.url())) {
            continue;
        }
        let shown = match (found, node_list) {
            (Found::Fulcrum { report: Ok(_), .. }, true) => {
                format!("{} (add it under Fulcrum servers)", found.summary())
            }
            (Found::Fulcrum { report: Err(_), .. }, _) | (_, true) => found.summary(),
            (_, false) => continue,
        };
        lines.push(vec![Piece::dim(format!("On {place}: {shown}"))]);
    }
    if let Some((at, label, there)) = &state.found_there {
        let nothing = if node_list {
            there.is_empty()
        } else {
            !there
                .iter()
                .any(|found| matches!(found, Found::Fulcrum { .. }))
        };
        if *at == state.config.network && nothing {
            lines.push(vec![Piece::dim(format!(
                "Nothing answers on {label} at the usual ports."
            ))]);
        }
    }
}

/// The Tailscale list's title.
fn tailscale_title(state: &SetupFlow) -> String {
    format!(
        "Tailscale computers · {}",
        network_label(state.config.network)
    )
}

/// The Tailscale network's computers that are online, or why
/// none shows.
fn tailscale_items(state: &SetupFlow) -> Vec<SetupItem> {
    match &state.tailscale {
        _ if state.tailscale_rx.is_some() => vec![SetupItem::info(vec![Piece::dim(
            "Asking Tailscale for its computers...",
        )])],
        None => Vec::new(),
        Some(Err(error)) => vec![
            SetupItem::info(vec![Piece::plain(format!("{error}."))]),
            SetupItem::info(vec![Piece::dim(
                "Sign in to Tailscale, or press [F] on the list to type a computer's name or address.",
            )]),
        ],
        Some(Ok(peers)) if peers.is_empty() => vec![SetupItem::info(vec![Piece::dim(
            "No other computer of your Tailscale network is online.",
        )])],
        Some(Ok(peers)) => {
            let mut items = vec![SetupItem::info(vec![Piece::dim(
                "Online computers of your Tailscale network:",
            )])];
            items.extend(peers.iter().enumerate().map(|(index, peer)| {
                SetupItem::new(
                    Target::Peer(index),
                    ItemKind::Choice,
                    peer.name.clone(),
                    index == state.tailscale_selected,
                )
                .with_value(vec![Piece::plain(peer.address.clone())])
            }));
            items
        }
    }
}

/// The Tailscale network's computers that are online.
fn render_setup_tailscale(frame: &mut Frame<'_>, area: Rect, state: &SetupFlow) {
    let lines = tailscale_items(state)
        .into_iter()
        .map(|item| match item.kind {
            ItemKind::Info => line(item.value),
            _ => item_line(
                format!("{} {}  ", selection_marker(item.selected), item.label),
                item,
            ),
        })
        .collect::<Vec<_>>();
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(format!(" {} ", tailscale_title(state)))
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// Renders the active mining dashboard.
fn render(frame: &mut Frame<'_>, snapshot: &RuntimeSnapshot, state: &TuiState) {
    let area = frame.area();
    // The runtime and events panes are only as tall as the runtime rows
    // need, so a tall window never shows empty boxes. Charts are off until
    // asked for; then they get the spare rows, or at least enough for every
    // selected chart, with the least important runtime rows giving way.
    let runtime_width = runtime_pane_width(area.width);
    let available = area.height.saturating_sub(3 + 3 + 4);
    let needed = u16::try_from(runtime_fields(snapshot, runtime_width).len())
        .unwrap_or(u16::MAX)
        .saturating_add(2);
    let (body_height, chart_height) = if state.charts.is_empty() {
        (needed.min(available), 0)
    } else {
        let charts = available
            .saturating_sub(needed)
            .max(charts_min_height(state))
            .min(available.saturating_sub(RUNTIME_MIN_ROWS.min(available)));
        (available - charts, charts)
    };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Length(3),
            Constraint::Length(body_height),
            Constraint::Length(chart_height),
            Constraint::Length(4),
            Constraint::Min(0),
        ])
        .split(area);

    render_header(frame, rows[0], snapshot);
    render_intensity(frame, rows[1], snapshot);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Length(runtime_width), Constraint::Min(0)])
        .split(rows[2]);
    render_stats(frame, body[0], snapshot);
    render_events(frame, body[1], state);
    if chart_height > 0 {
        render_charts(frame, rows[3], state);
    }
    render_footer(frame, rows[4], state);

    if state.show_help {
        render_help(frame, area);
    }
    if state.settings_mode {
        render_settings(frame, area, snapshot);
    }
    if state.advanced_mode {
        render_advanced(frame, area, snapshot, state.donation_shown);
    }
    if state.logs_mode {
        render_logs(frame, area, state);
    }
    if let Some(lines) = state.connect.as_ref() {
        render_connect(frame, area, lines, snapshot);
    }
    if let Some(cursor) = state.chart_options {
        render_chart_options(frame, area, state, cursor);
    }
}

/// Renders the chart options menu: one checkbox per chart.
fn render_chart_options(frame: &mut Frame<'_>, area: Rect, state: &TuiState, cursor: usize) {
    let width = 52.min(area.width);
    let height = (ChartMetric::ALL.len() as u16 + 6).min(area.height);
    let popup = Rect {
        x: area.x + (area.width - width) / 2,
        y: area.y + (area.height - height) / 2,
        width,
        height,
    };
    frame.render_widget(Clear, popup);
    let mut lines = vec![
        Line::from(Span::styled(
            "Space toggles · A all · N none · Enter closes",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(""),
    ];
    for (index, metric) in ChartMetric::ALL.iter().enumerate() {
        let mark = if state.chart_selection.contains(metric) {
            "[x]"
        } else {
            "[ ]"
        };
        let note = if metric_reported(state, *metric) {
            ""
        } else {
            "  (not reported)"
        };
        let style = if index == cursor {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        lines.push(Line::from(Span::styled(
            format!(" {mark} {}{note} ", metric.title()),
            style,
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(if state.charts.is_empty() {
        "Charts hidden · G shows them"
    } else {
        "Charts shown · G hides them"
    }));
    frame.render_widget(
        Paragraph::new(lines).block(
            Block::default()
                .title(" Chart options ")
                .borders(Borders::ALL),
        ),
        popup,
    );
}

/// Renders the dashboard header and live connection state.
fn render_header(frame: &mut Frame<'_>, area: Rect, snapshot: &RuntimeSnapshot) {
    let mut state_text = if snapshot.pending_winners > 0 {
        "WINNER PENDING (GPU PAUSED)".to_string()
    } else {
        format!("{:?}", snapshot.state).to_ascii_uppercase()
    };
    if snapshot.search.waiting_for_job {
        state_text.push_str(" (all nonces tried, waiting for next job)");
    }
    let gpus = if snapshot.gpus.len() > 1 {
        format!("{} GPUs", snapshot.gpus.len())
    } else if snapshot.gpus.is_empty() && snapshot.rigs.is_some() {
        // `--rigs-only`.
        "no GPU here · rigs mine".to_owned()
    } else {
        format!(
            "{} device {}",
            snapshot.gpu_backend.to_ascii_uppercase(),
            snapshot.gpu_device
        )
    };
    let line = Line::from(vec![
        Span::styled(" PICKAXE ", Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(format!("PHOTON   {state_text}   {gpus}")),
    ]);
    frame.render_widget(
        Paragraph::new(line).block(with_update_notice(Block::default().borders(Borders::ALL))),
        area,
    );
}

/// Renders the GPU intensity control and current value.
fn render_intensity(frame: &mut Frame<'_>, area: Rect, snapshot: &RuntimeSnapshot) {
    let ratio = f64::from(snapshot.search.intensity.min(100)) / 100.0;
    let gauge = Gauge::default()
        .block(
            Block::default()
                .title(" GPU intensity ")
                .borders(Borders::ALL),
        )
        .gauge_style(Style::default().fg(Color::Cyan))
        .ratio(ratio)
        .label(format!("{}%", snapshot.search.intensity));
    frame.render_widget(gauge, area);
}

/// Width of the label column in the runtime pane.
const RUNTIME_LABEL_WIDTH: usize = 11;

/// One labelled group of runtime rows. When the pane is too short, the
/// group with the largest `priority` number is dropped first.
struct RuntimeField {
    priority: u8,
    lines: Vec<Line<'static>>,
}

impl RuntimeField {
    /// Lays out `rows` under a fixed-width label; continuation rows are
    /// indented to the value column.
    fn new(label: &str, rows: Vec<String>, priority: u8) -> Self {
        let lines = rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| {
                let label = if index == 0 { label } else { "" };
                Line::from(vec![
                    Span::styled(
                        format!("{label:<RUNTIME_LABEL_WIDTH$}"),
                        Style::default().fg(Color::Cyan),
                    ),
                    Span::raw(row),
                ])
            })
            .collect();
        Self { priority, lines }
    }
}

/// Keeps fields in priority order while they fit `height` rows, so a
/// short pane still fills its space, then shows them in display order.
fn fit_runtime_fields(fields: Vec<RuntimeField>, height: usize) -> Vec<Line<'static>> {
    let mut order = (0..fields.len()).collect::<Vec<_>>();
    order.sort_by_key(|&index| (fields[index].priority, index));
    let mut keep = vec![false; fields.len()];
    let mut used = 0;
    for index in order {
        let rows = fields[index].lines.len();
        if used + rows <= height {
            keep[index] = true;
            used += rows;
        }
    }
    fields
        .into_iter()
        .zip(keep)
        .filter(|(_, keep)| *keep)
        .flat_map(|(field, _)| field.lines)
        .collect()
}

/// Wraps a value to `width` columns without dropping any of it: breaks
/// between " · " parts first, then between words, then splits a single
/// over-long word into even pieces.
fn wrap_value(value: &str, width: usize) -> Vec<String> {
    let width = width.max(8);
    let mut rows = Vec::new();
    let mut current = String::new();
    push_wrapped(value, &[" · ", " "], width, &mut rows, &mut current);
    if !current.is_empty() || rows.is_empty() {
        rows.push(current);
    }
    rows
}

/// Appends `text` to the wrapped rows, splitting on the coarsest separator
/// that makes each piece fit.
fn push_wrapped(
    text: &str,
    separators: &[&str],
    width: usize,
    rows: &mut Vec<String>,
    current: &mut String,
) {
    let Some((separator, finer)) = separators.split_first() else {
        let chars = text.chars().collect::<Vec<_>>();
        let pieces = chars.len().div_ceil(width).max(1);
        let size = chars.len().div_ceil(pieces).max(1);
        let mut chunks = chars.chunks(size).peekable();
        while let Some(chunk) = chunks.next() {
            let piece = chunk.iter().collect::<String>();
            if chunks.peek().is_some() {
                rows.push(piece);
            } else {
                *current = piece;
            }
        }
        return;
    };
    for part in text.split(separator) {
        let part_len = part.chars().count();
        let joined = if current.is_empty() {
            part_len
        } else {
            current.chars().count() + separator.chars().count() + part_len
        };
        if joined <= width {
            if !current.is_empty() {
                current.push_str(separator);
            }
            current.push_str(part);
            continue;
        }
        if !current.is_empty() {
            rows.push(std::mem::take(current));
        }
        if part_len <= width {
            current.push_str(part);
        } else {
            push_wrapped(part, finer, width, rows, current);
        }
    }
}

/// The full PHOTON target as big-endian hex in 8-digit groups, with as many
/// groups per row as the width allows (8, 4, 2 or 1).
fn target_rows(target_le_hex: &str, width: usize) -> Vec<String> {
    let Ok(mut bytes) = hex::decode(target_le_hex.trim()) else {
        return vec!["unavailable".into()];
    };
    if bytes.len() != 32 {
        return vec!["unavailable".into()];
    }
    bytes.reverse();
    let groups = bytes.chunks(4).map(hex::encode).collect::<Vec<_>>();
    let mut per_row = 8;
    while per_row > 1 && per_row * 9 - 1 > width {
        per_row /= 2;
    }
    groups.chunks(per_row).map(|row| row.join(" ")).collect()
}

/// Formats an integer with thousands separators.
fn group_digits(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// Formats a count with a 1000-based K/M/G/T/P/E suffix.
fn format_si_count(value: f64) -> String {
    const UNITS: [&str; 7] = ["", " K", " M", " G", " T", " P", " E"];
    let mut value = if value.is_finite() {
        value.max(0.0)
    } else {
        0.0
    };
    let mut unit = 0;
    while unit + 1 < UNITS.len() && value >= 1000.0 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}{}", UNITS[unit])
    }
}

/// Formats seconds as its two or three most significant units.
fn format_duration(seconds: f64) -> String {
    let total = if seconds.is_finite() && seconds > 0.0 {
        seconds.round() as u64
    } else {
        0
    };
    let (days, hours, minutes, secs) = (
        total / 86_400,
        total / 3_600 % 24,
        total / 60 % 60,
        total % 60,
    );
    if days > 0 {
        format!("{days}d {hours:02}h {minutes:02}m")
    } else if hours > 0 {
        format!("{hours}h {minutes:02}m {secs:02}s")
    } else if minutes > 0 {
        format!("{minutes}m {secs:02}s")
    } else {
        format!("{secs}s")
    }
}

/// Renders live hash rates, winners and GPU statistics. Every value is
/// shown in full: long values wrap under their label, and when the pane is
/// too short the least important fields are left out.
fn render_stats(frame: &mut Frame<'_>, area: Rect, snapshot: &RuntimeSnapshot) {
    let inner_height = area.height.saturating_sub(2) as usize;
    let lines = fit_runtime_fields(runtime_field_groups(snapshot, area.width), inner_height);
    frame.render_widget(
        Paragraph::new(lines).block(Block::default().title(" Runtime ").borders(Borders::ALL)),
        area,
    );
}

/// Width of the runtime pane: enough for the full target on one row when
/// the window allows, at most 58% of a narrow window, and never less than
/// half; the events pane gets the rest.
fn runtime_pane_width(total: u16) -> u16 {
    const PREFERRED: u16 = 2 + RUNTIME_LABEL_WIDTH as u16 + 71;
    PREFERRED.min(total * 58 / 100).max(total / 2)
}

/// Every runtime row at `pane_width`, before any are dropped for height.
fn runtime_fields(snapshot: &RuntimeSnapshot, pane_width: u16) -> Vec<Line<'static>> {
    runtime_field_groups(snapshot, pane_width)
        .into_iter()
        .flat_map(|field| field.lines)
        .collect()
}

/// Builds the labelled runtime fields for a pane `pane_width` columns wide.
fn runtime_field_groups(snapshot: &RuntimeSnapshot, pane_width: u16) -> Vec<RuntimeField> {
    let inner_width = pane_width.saturating_sub(2) as usize;
    let value_width = inner_width.saturating_sub(RUNTIME_LABEL_WIDTH);
    let wrap = |value: String| wrap_value(&value, value_width);
    let search = &snapshot.search;
    let telemetry = &snapshot.gpu_telemetry;
    let efficiency = telemetry.candidates_per_watt(search.current_rate);
    let last_error = snapshot.last_error.as_deref().unwrap_or("none");
    let hash_rate = crate::telemetry::format_hash_rate;

    let odds = match (
        win_probability(&snapshot.photon_target_le, snapshot.network),
        expected_winner_seconds(&snapshot.photon_target_le, search.rate, snapshot.network),
    ) {
        (Some(probability), _) if snapshot.pending_winners > 0 => format!(
            "1 win per {} hashes · waiting for winner resolution",
            format_si_count(1.0 / probability)
        ),
        (Some(probability), Some(seconds)) => format!(
            "1 win per {} hashes · ~{} at avg rate",
            format_si_count(1.0 / probability),
            format_duration(seconds)
        ),
        (Some(probability), None) => {
            format!("1 win per {} hashes", format_si_count(1.0 / probability))
        }
        _ => "waiting for the live target".into(),
    };
    // A rig shows each GPU's own rate and health under the totals.
    let several = snapshot.gpus.len() > 1;
    let per_gpu = snapshot
        .gpus
        .iter()
        .zip(&search.gpus)
        .enumerate()
        .filter(|_| several)
        .map(|(position, (gpu, gpu_search))| {
            let status = match gpu_search.status {
                GpuStatus::Mining => String::new(),
                GpuStatus::Recovering => " · recovering".into(),
                GpuStatus::Stopped => " · stopped".into(),
            };
            // Telemetry shows only when the card reports it.
            let reported = [
                (gpu.telemetry.temperature_c, " C"),
                (gpu.telemetry.power_watts, " W"),
            ]
            .into_iter()
            .filter_map(|(value, unit)| value.map(|value| format!(" · {value:.1}{unit}")))
            .collect::<String>();
            RuntimeField::new(
                &format!("GPU {position}"),
                wrap(format!(
                    "{} · {}:{} · {}{reported}{status}",
                    gpu.name,
                    gpu.backend.as_str(),
                    gpu.device,
                    hash_rate(gpu_search.active_rate),
                )),
                2,
            )
        })
        .collect::<Vec<_>>();

    // A coordinator shows its rigs' rate too; with no GPU of its own, only
    // theirs.
    let rigs_rate = snapshot.rigs.as_ref().map(|rigs| rigs.rate);
    let mut fields = vec![
        RuntimeField::new(
            "Hashrate",
            wrap(match (snapshot.network, rigs_rate) {
                (_, Some(rigs)) if snapshot.gpus.is_empty() => {
                    format!("{} from the rigs", hash_rate(rigs))
                }
                (_, Some(rigs)) => format!(
                    "{} here + {} rigs = {} · avg here {}",
                    hash_rate(search.current_rate),
                    hash_rate(rigs),
                    hash_rate(search.current_rate + rigs),
                    hash_rate(search.rate),
                ),
                (MiningNetwork::Chipnet, None) => format!(
                    "now {} · active GPU {} · wall avg {}",
                    hash_rate(search.current_rate),
                    hash_rate(search.active_rate),
                    hash_rate(search.rate),
                ),
                (MiningNetwork::Mainnet, None) => format!(
                    "{} · avg {} · peak {}",
                    hash_rate(search.current_rate),
                    hash_rate(search.rate),
                    hash_rate(search.peak_rate),
                ),
            }),
            1,
        ),
        RuntimeField::new(
            "Wins",
            wrap(format!(
                "{} found · {} stale · {} rejected · {} pending",
                snapshot.verified_winners,
                snapshot.stale_winners,
                search.rejected_winners,
                snapshot.pending_winners
            )),
            1,
        ),
        RuntimeField::new("Odds", wrap(odds), 3),
        RuntimeField::new(
            "Target",
            target_rows(&snapshot.photon_target_le, value_width),
            6,
        ),
        RuntimeField::new(
            "Work",
            wrap(format!(
                "{} candidates · {} batches · {} key switches",
                group_digits(search.candidates),
                group_digits(search.batches),
                group_digits(search.key_rotations)
            )),
            5,
        ),
        RuntimeField::new(
            "Uptime",
            wrap(format_duration(search.elapsed_secs as f64)),
            4,
        ),
        RuntimeField::new(
            if several { "All GPUs" } else { "GPU" },
            wrap(format!(
                "util {} · {} · {} · VRAM {}",
                format_metric(telemetry.gpu_utilization_percent, "%"),
                format_metric(telemetry.temperature_c, " C"),
                format_metric(telemetry.power_watts, " W"),
                format_metric(telemetry.vram_used_mib, " MiB"),
            )),
            3,
        ),
        RuntimeField::new(
            "Clocks",
            wrap(format!(
                "core {} · memory {} · {}",
                format_whole(telemetry.graphics_clock_mhz, " MHz"),
                format_whole(telemetry.memory_clock_mhz, " MHz"),
                efficiency
                    .map(|value| format!("{} cand/s/W", format_si_count(value)))
                    .unwrap_or_else(|| "N/A cand/s/W".into()),
            )),
            9,
        ),
        RuntimeField::new("Payout", wrap(snapshot.payout_address.clone()), 7),
        RuntimeField::new(
            "Chain",
            wrap(format!(
                "height {} · generation {} · checks {}",
                snapshot.height,
                snapshot.generation_id,
                group_digits(snapshot.state_checks)
            )),
            6,
        ),
        RuntimeField::new(
            "Baton",
            wrap(format!("{}:{}", snapshot.baton_txid, snapshot.baton_vout)),
            8,
        ),
        RuntimeField::new("Endpoint", wrap(redact_endpoint(&snapshot.endpoint)), 8),
        RuntimeField::new(
            "Network",
            wrap(format!(
                "reconnects {} · rotations {} · jobs {}",
                snapshot.reconnects, snapshot.endpoint_rotations, snapshot.job_changes
            )),
            5,
        ),
        // The Source row names where jobs come from.
        RuntimeField::new(
            "Source",
            wrap(format!(
                "{} · {} · errors: transport {} · refresh {} ({} in a row)",
                snapshot.job_source.label(),
                if snapshot.source_degraded {
                    "degraded"
                } else {
                    "healthy"
                },
                snapshot.transport_failures,
                snapshot.transient_refresh_failures,
                snapshot.consecutive_refresh_failures
            )),
            5,
        ),
        RuntimeField::new(
            "Last error",
            wrap(last_error.to_string()),
            if snapshot.last_error.is_some() { 2 } else { 9 },
        ),
    ];
    // Why the node is skipped, while it is, before the last
    // error.
    if let crate::job_source::JobSourceStatus::FulcrumNodeDown {
        trouble, reason, ..
    } = &snapshot.job_source
    {
        let at = fields.len() - 1;
        fields.insert(
            at,
            RuntimeField::new("Node", wrap(format!("{}: {reason}", trouble.label())), 2),
        );
    }
    fields.splice(1..1, per_gpu);
    if let Some(rigs) = snapshot.rigs.as_ref() {
        // Each rig, when it was last heard, and its GPUs under
        // it; a GPU that needs a look (not mining, hot, rejected winners or
        // an error) keeps its row when space is short.
        let mut at = 1;
        for rig in &rigs.rigs {
            fields.insert(
                at,
                RuntimeField::new(
                    "  Rig",
                    wrap(format!(
                        "{} · {} GPUs · {} · winners {} · {}m · seen {}s ago",
                        rig.name,
                        rig.gpus,
                        crate::telemetry::format_hash_rate(rig.rate),
                        rig.winners,
                        rig.connected_secs / 60,
                        rig.last_seen_secs
                    )),
                    4,
                ),
            );
            at += 1;
            for gpu in &rig.devices {
                let mut text = format!(
                    "{} · {} · {} · {} · winners {}",
                    gpu.name,
                    gpu.status,
                    crate::telemetry::format_hash_rate(gpu.rate),
                    gpu.health(),
                    gpu.winners
                );
                if gpu.rejected > 0 {
                    text.push_str(&format!(" (rejected {})", gpu.rejected));
                }
                if let Some(error) = &gpu.error {
                    text.push_str(&format!(" · {error}"));
                }
                fields.insert(
                    at,
                    RuntimeField::new("    GPU", wrap(text), if gpu.troubled() { 2 } else { 6 }),
                );
                at += 1;
            }
        }
        fields.insert(
            1,
            RuntimeField::new(
                "Rigs",
                wrap(format!(
                    "{} connected · {} GPUs · {} · winners {} (rejected {}) · {} · [I] how rigs join",
                    rigs.connected,
                    rigs.gpus,
                    crate::telemetry::format_hash_rate(rigs.rate),
                    rigs.winners,
                    rigs.rejected,
                    rigs.listen,
                )),
                3,
            ),
        );
    }
    fields
}

/// The mining GPUs as `CUDA:0 + WGPU:1`.
fn gpu_list(snapshot: &RuntimeSnapshot) -> String {
    if snapshot.gpus.is_empty() && snapshot.rigs.is_some() {
        return "none here; the rigs mine".to_owned();
    }
    if snapshot.gpus.is_empty() {
        return format!(
            "{}:{}",
            snapshot.gpu_backend.to_ascii_uppercase(),
            snapshot.gpu_device
        );
    }
    snapshot
        .gpus
        .iter()
        .map(|gpu| {
            format!(
                "{}:{}",
                gpu.backend.as_str().to_ascii_uppercase(),
                gpu.device
            )
        })
        .collect::<Vec<_>>()
        .join(" + ")
}

/// Rounds a positive value up to 1, 1.5, 2, 2.5, 3, 4, 5, 6 or 8 times a
/// power of ten, so chart labels read as round numbers.
fn nice_ceiling(value: f64) -> f64 {
    if !value.is_finite() || value <= 1.0 {
        return 1.0;
    }
    let magnitude = 10f64.powf(value.log10().floor());
    [1.0, 1.5, 2.0, 2.5, 3.0, 4.0, 5.0, 6.0, 8.0, 10.0]
        .into_iter()
        .map(|step| step * magnitude)
        .find(|candidate| *candidate >= value)
        .unwrap_or(10.0 * magnitude)
}

/// Whether the GPU has reported `metric` yet. Before the first sample
/// every metric counts as reported, so its chart space is kept.
fn metric_reported(state: &TuiState, metric: ChartMetric) -> bool {
    state.history.is_empty()
        || state
            .history
            .iter()
            .any(|sample| metric.value(sample).is_some())
}

/// Rows the selected charts need at their smallest, including the time
/// axis under the bottom chart.
fn charts_min_height(state: &TuiState) -> u16 {
    let mut any_chart = false;
    let rows = state
        .charts
        .iter()
        .map(|metric| {
            if metric_reported(state, *metric) {
                any_chart = true;
                CHART_MIN_ROWS
            } else {
                CHART_NOTE_ROWS
            }
        })
        .sum::<u16>();
    if any_chart {
        rows + CHART_AXIS_ROWS
    } else {
        rows
    }
}

/// Stacks the selected charts top to bottom in the order chosen. Reported
/// metrics share the height equally; one the GPU does not report is a
/// short note. Only the bottom chart carries the time axis.
fn render_charts(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    // Keep charts in the chosen order while they fit at their smallest.
    let mut shown = Vec::new();
    let mut used = 0u16;
    for metric in &state.charts {
        let reported = metric_reported(state, *metric);
        let rows = if reported {
            CHART_MIN_ROWS
        } else {
            CHART_NOTE_ROWS
        };
        let axis = if reported && !shown.iter().any(|(_, reported)| *reported) {
            CHART_AXIS_ROWS
        } else {
            0
        };
        if used + rows + axis > area.height && !shown.is_empty() {
            break;
        }
        used += rows + axis;
        shown.push((*metric, reported));
    }
    // Charts share the rows left after the notes and the time axis; the
    // bottom chart also gets the axis rows.
    let axis_chart = shown.iter().rposition(|(_, reported)| *reported);
    let charts = shown.iter().filter(|(_, reported)| *reported).count() as u16;
    let notes = shown.len() as u16 - charts;
    let pool = area
        .height
        .saturating_sub(notes * CHART_NOTE_ROWS)
        .saturating_sub(if charts > 0 { CHART_AXIS_ROWS } else { 0 });
    let mut remainder = if charts > 0 { pool % charts } else { 0 };
    let heights = shown
        .iter()
        .enumerate()
        .map(|(index, (_, reported))| {
            if !*reported {
                return CHART_NOTE_ROWS;
            }
            let mut rows = pool / charts.max(1);
            if remainder > 0 {
                rows += 1;
                remainder -= 1;
            }
            if axis_chart == Some(index) {
                rows += CHART_AXIS_ROWS;
            }
            rows
        })
        .collect::<Vec<_>>();
    let cells = Layout::default()
        .direction(Direction::Vertical)
        .constraints(heights.iter().map(|rows| Constraint::Length(*rows)))
        .split(area);
    for (index, ((metric, _), cell)) in shown.iter().zip(cells.iter()).enumerate() {
        render_metric_chart(frame, *cell, state, *metric, axis_chart == Some(index));
    }
}

/// Charts the last hour of one metric; a hash-rate dip to zero shows idle
/// GPU time.
fn render_metric_chart(
    frame: &mut Frame<'_>,
    area: Rect,
    state: &TuiState,
    metric: ChartMetric,
    time_axis: bool,
) {
    let step = HISTORY_SAMPLE_INTERVAL.as_secs_f64();
    let window = HISTORY_CAP as f64 * step;
    let newest = state.history.len().saturating_sub(1) as f64;
    let points = state
        .history
        .iter()
        .enumerate()
        .filter_map(|(index, sample)| {
            metric
                .value(sample)
                .map(|value| ((index as f64 - newest) * step, value))
        })
        .collect::<Vec<_>>();
    let current = state.history.back().and_then(|sample| metric.value(sample));
    let block = Block::default()
        .title(match current {
            Some(value) => format!(
                " {} · {} · last 60 min ",
                metric.title(),
                metric.format(value)
            ),
            None => format!(" {} · last 60 min ", metric.title()),
        })
        .borders(Borders::ALL);
    if points.is_empty() {
        let message = if state.history.is_empty() {
            "collecting samples…".to_string()
        } else {
            format!(
                "{} is not reported by this GPU",
                metric.title().to_ascii_lowercase()
            )
        };
        frame.render_widget(
            Paragraph::new(message)
                .style(Style::default().fg(Color::DarkGray))
                .block(block),
            area,
        );
        return;
    }
    let top = metric.axis_top(
        points
            .iter()
            .map(|(_, value)| *value)
            .fold(0.0_f64, f64::max),
    );
    let minutes = |seconds: f64| format!("{:.0}m", seconds / 60.0);
    let mut x_axis = Axis::default()
        .style(Style::default().fg(Color::DarkGray))
        .bounds([-window, 0.0]);
    if time_axis {
        x_axis = x_axis.labels([
            Span::raw(format!("-{}", minutes(window))),
            Span::raw(format!("-{}", minutes(window / 2.0))),
            Span::raw("now"),
        ]);
    }
    // A short chart has room for the bottom and top labels only.
    let y_labels = if area.height >= 8 {
        vec![
            Span::raw(metric.format(0.0)),
            Span::raw(metric.format(top / 2.0)),
            Span::raw(metric.format(top)),
        ]
    } else {
        vec![Span::raw(metric.format(0.0)), Span::raw(metric.format(top))]
    };
    // Each token retains its own trace alongside the total.
    // PHOTON and ELECTRIC rates are different proof workloads, not an A/B comparison.
    let token_points: Vec<_> = if metric == ChartMetric::Hashrate {
        state.tokens.as_ref().map_or_else(Vec::new, |tokens| {
            tokens
                .split
                .iter()
                .enumerate()
                .map(|(token, row)| {
                    let points = state
                        .history
                        .iter()
                        .enumerate()
                        .filter_map(|(index, sample)| {
                            sample
                                .tokens
                                .get(token)
                                .map(|value| ((index as f64 - newest) * step, *value))
                        })
                        .collect::<Vec<_>>();
                    (row.name.as_str(), points)
                })
                .collect()
        })
    } else {
        Vec::new()
    };
    let mut datasets = vec![Dataset::default()
        .marker(symbols::Marker::Braille)
        .graph_type(GraphType::Line)
        .style(Style::default().fg(Color::Cyan))
        .data(&points)];
    for (index, (name, points)) in token_points.iter().enumerate() {
        datasets.push(
            Dataset::default()
                .name(*name)
                .marker(symbols::Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::default().fg(if index % 2 == 0 {
                    Color::Yellow
                } else {
                    Color::Magenta
                }))
                .data(points),
        );
    }
    let chart = Chart::new(datasets).block(block).x_axis(x_axis).y_axis(
        Axis::default()
            .style(Style::default().fg(Color::DarkGray))
            .bounds([0.0, top])
            .labels(y_labels),
    );
    frame.render_widget(chart, area);
}

/// Formats an optional GPU metric as a whole number.
fn format_whole(value: Option<f64>, unit: &str) -> String {
    value
        .map(|value| format!("{value:.0}{unit}"))
        .unwrap_or_else(|| "N/A".into())
}

/// Formats an optional GPU metric for the dashboard.
fn format_metric(value: Option<f64>, unit: &str) -> String {
    value
        .map(|value| format!("{value:.1}{unit}"))
        .unwrap_or_else(|| "N/A".into())
}

/// Renders the bounded runtime event list.
fn render_events(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let height = area.height.saturating_sub(2) as usize;
    let width = area.width.saturating_sub(2) as usize;
    // Newest first. Events keep their full text and wrap with a hanging
    // indent, so a wider pane shows more per row and nothing is cut out.
    let mut items: Vec<ListItem<'_>> = Vec::new();
    let mut used = 0;
    for event in state.events.iter().rev() {
        let mut rows = wrap_value(event, width.saturating_sub(2))
            .into_iter()
            .enumerate()
            .map(|(index, row)| if index == 0 { row } else { format!("  {row}") })
            .map(Line::from)
            .collect::<Vec<_>>();
        if used + rows.len() > height {
            if items.is_empty() {
                rows.truncate(height);
                items.push(ListItem::new(rows));
            }
            break;
        }
        used += rows.len();
        items.push(ListItem::new(rows));
    }
    frame.render_widget(
        List::new(items).block(
            Block::default()
                .title(" Recent events ")
                .borders(Borders::ALL),
        ),
        area,
    );
}

/// Renders keyboard shortcuts and the command prompt.
fn render_footer(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let text = if state.command_mode {
        vec![Line::from(vec![
            Span::styled("/", Style::default().fg(Color::Cyan)),
            Span::raw(state.command_input.as_str()),
        ])]
    } else if state.tokens.is_some() {
        vec![
            Line::from("[P] pause  [+/-] intensity  [S] shares  [A] advanced  [F] pot/QR"),
            Line::from(
                "[Tab] token  [G] charts  [O] charts options  [L] logs  [B] profiles  [Q] quit",
            ),
            Line::from(state.status_line.as_str()),
        ]
    } else {
        vec![
            Line::from(
                "[/] command  [P] pause  [+/-] intensity  [R] reconnect  [S] settings  [G] charts  [B] profiles  [Q] quit",
            ),
            Line::from(state.status_line.as_str()),
        ]
    };
    frame.render_widget(
        Paragraph::new(text)
            .block(Block::default().borders(Borders::ALL))
            .wrap(Wrap { trim: false }),
        area,
    );
}

/// Renders active miner configuration.
fn render_settings(frame: &mut Frame<'_>, area: Rect, snapshot: &RuntimeSnapshot) {
    let popup = centered_rect(82, 62, area);
    frame.render_widget(Clear, popup);
    let row = |name: &str, value: String, keys: &str| {
        Line::from(vec![
            Span::raw(format!("{name:<11}{value}   ")),
            Span::styled(keys.to_string(), Style::default().fg(Color::DarkGray)),
        ])
    };
    let settings = Paragraph::new(vec![
        Line::from(Span::styled(
            "Mining settings",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        row(
            "Address",
            shorten(&snapshot.payout_address, 56),
            "[A] change",
        ),
        row(
            "Intensity",
            format!("{}%", snapshot.search.intensity),
            "[+/-] change",
        ),
        row(
            "Fulcrum",
            shorten(&redact_endpoint(&snapshot.endpoint), 48),
            "[F] use another server   [R] reconnect",
        ),
        row("GPU", gpu_list(snapshot), ""),
        row(
            "Network",
            network_label(snapshot.network).to_string(),
            "",
        ),
        Line::from(""),
        Line::from(Span::styled(
            "Address and intensity are saved to your profile when you stop. [F] lasts this session.",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            "Hardware, network, token, GPU and saved servers and nodes are set in setup.",
            Style::default().fg(Color::DarkGray),
        )),
        Line::from("[S/Esc] close settings"),
    ])
    .block(Block::default().title(" Settings ").borders(Borders::ALL))
    .wrap(Wrap { trim: false });
    frame.render_widget(settings, popup);
}

/// Advanced settings: the token donation, a share of the mining work,
/// shown once opened with `d`, and a coordinator's start values.
fn render_advanced(
    frame: &mut Frame<'_>,
    area: Rect,
    snapshot: &RuntimeSnapshot,
    donation_shown: bool,
) {
    let popup = centered_rect(82, 80, area);
    frame.render_widget(Clear, popup);
    let dim = |text: String| Line::from(Span::styled(text, Style::default().fg(Color::DarkGray)));
    // What: Advanced settings lists this session's settings and where each
    // changes, then the donation, hidden until D.
    // Why: the owner's rule (2026-12-12): Advanced holds every setting, not a
    // page with the donation alone on it.
    // Look here if: Advanced settings shows the donation by itself.
    let mut lines = vec![
        Line::from(format!(
            "Address    {}",
            shorten(&snapshot.payout_address, 48)
        )),
        Line::from(format!("Intensity  {}%", snapshot.search.intensity)),
        Line::from(format!(
            "Fulcrum    {}",
            shorten(&redact_endpoint(&snapshot.endpoint), 48)
        )),
        dim("Address, intensity and Fulcrum server change in Settings [S], while mining.".into()),
        Line::from(""),
        Line::from(format!("Network    {}", network_label(snapshot.network))),
        Line::from(format!("GPU        {}", gpu_list(snapshot))),
    ];
    // A coordinator's start values, read-only.
    if let Some(rigs) = snapshot.rigs.as_ref() {
        lines.push(Line::from(format!("Rigs join on {}", rigs.listen)));
        if let Some(fee) = rigs.fee_bps {
            lines.push(Line::from(format!(
                "Public Solo Endpoint, fee {}.{:02}% of each rig's mining time",
                fee / 100,
                fee % 100
            )));
        }
        if snapshot.gpus.is_empty() {
            lines.push(Line::from("This PC: only the rigs mine"));
        }
    }
    // The launcher's host fee, read-only.
    if let Some(host) = &snapshot.host_fee {
        lines.push(Line::from(format!("Host fee   {host}")));
    }
    lines.push(dim(
        "Network, GPUs, rigs: set in setup or on the command line · restart to apply".into(),
    ));
    lines.push(Line::from(""));
    if donation_shown {
        lines.extend([Line::from(vec![
            Span::raw(format!(
                "▾ Donation   {}   ",
                crate::donation::donation_label(snapshot.token_donation, snapshot.next_donation)
            )),
            Span::styled(
                "[←/→] change  [D] close",
                Style::default().fg(Color::DarkGray),
            ),
        ])]);
    } else {
        lines.push(Line::from(vec![
            Span::raw("▸ Donation   "),
            Span::styled("[D]", Style::default().fg(Color::DarkGray)),
        ]));
    }
    lines.extend([Line::from(""), Line::from("[A/Esc] close")]);
    frame.render_widget(
        Paragraph::new(lines)
            .block(
                Block::default()
                    .title(" Advanced settings ")
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        popup,
    );
}

/// Connection info: the command each rig runs to join this coordinator, one
/// per address and numbered for copying, with Tailscale for rigs elsewhere.
fn render_connect(
    frame: &mut Frame<'_>,
    area: Rect,
    lines: &[(crate::reach::Place, String)],
    snapshot: &RuntimeSnapshot,
) {
    use crate::reach::Place;
    let popup = centered_rect(90, 70, area);
    frame.render_widget(Clear, popup);
    let dim = |text: &str| {
        Line::from(Span::styled(
            text.to_owned(),
            Style::default().fg(Color::DarkGray),
        ))
    };
    let mut text = vec![
        Line::from(Span::styled(
            "How rigs join",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        dim("Run this on each rig, a computer with GPUs and Pickaxe:"),
    ];
    let mut setup_heading = false;
    for (number, (place, command)) in lines.iter().enumerate() {
        // After the commands, the one-line addresses the
        // setup's Join a GPU pool or farm takes.
        if command.starts_with("stratum2+tcp://") && !setup_heading {
            setup_heading = true;
            text.push(Line::from(""));
            text.push(dim(
                "Or in the setup (GPU mining, Mining: Join a GPU pool or farm), paste:",
            ));
        }
        text.push(Line::from(""));
        text.push(Line::from(format!("[{}] {}", number + 1, place.label())));
        text.push(Line::from(format!("    {command}")));
    }
    text.push(Line::from(""));
    if snapshot.rigs.as_ref().is_some_and(|rigs| rigs.public) {
        text.push(dim(
            "Public Solo Endpoint: each rig puts its own payout address in place of YOUR_BCH_ADDRESS, and its wins are claimed to it.",
        ));
    }
    if lines.iter().all(|(place, _)| *place == Place::ThisComputer) {
        text.push(dim(
            "Only rigs on this computer can join. For rigs on other computers, listen on every interface: --rigs-listen 0.0.0.0:3340.",
        ));
    } else if !lines.iter().any(|(place, _)| *place == Place::Tailscale) {
        text.push(dim(crate::reach::TAILSCALE_HINT));
    }
    text.push(Line::from(""));
    text.push(Line::from(format!(
        "[1-{}] copy   [I/Esc] close",
        lines.len().max(1)
    )));
    frame.render_widget(
        Paragraph::new(text)
            .block(
                Block::default()
                    .title(" Connection info ")
                    .borders(Borders::ALL),
            )
            .wrap(Wrap { trim: false }),
        popup,
    );
}

/// Renders the interactive keyboard help panel.
fn render_help(frame: &mut Frame<'_>, area: Rect) {
    let popup = centered_rect(76, 72, area);
    frame.render_widget(Clear, popup);
    let help = Paragraph::new(vec![
        Line::from(Span::styled(
            "Pickaxe controls",
            Style::default().add_modifier(Modifier::BOLD),
        )),
        Line::from(""),
        Line::from("+ / ]        increase intensity 10%"),
        Line::from("- / [        decrease intensity 10%"),
        Line::from("arrows       adjust intensity 5%"),
        Line::from("Space / P    pause or resume"),
        Line::from("R            reconnect through the next server"),
        Line::from("S            settings"),
        Line::from("A            advanced settings"),
        Line::from("I            connection info: the command rigs run to join"),
        Line::from("G            show or hide charts (hash rate and temperature at first)"),
        Line::from("O            chart options: pick which charts to show"),
        Line::from("/ (: or C)   command bar"),
        Line::from("?            close/open help"),
        Line::from("Q / Ctrl+C   graceful quit"),
        Line::from(""),
        Line::from("Commands:"),
        Line::from("  /intensity <10-100> | /pause | /resume | /reconnect"),
        Line::from("  /address <cashaddr> | /endpoint <wss://...> | /endpoint auto"),
        Line::from("  /status | /config | /devices | /backend | /logs"),
        Line::from("  /chart shows the ticked charts | /chart options picks them"),
        Line::from("  /chart off | /chart all"),
        Line::from("  /chart add <names> | /chart remove <names> | /chart <names>"),
        Line::from("      names: hash temp power fan util clock"),
        Line::from("  /benchmark | /help | /quit"),
        Line::from(""),
        Line::from(Span::styled(
            crate::attribution::LINE,
            Style::default().fg(Color::DarkGray),
        )),
        Line::from(Span::styled(
            crate::attribution::LICENSE,
            Style::default().fg(Color::DarkGray),
        )),
    ])
    .block(Block::default().title(" Help ").borders(Borders::ALL))
    .wrap(Wrap { trim: false });
    frame.render_widget(help, popup);
}

/// Renders the diagnostic event log.
fn render_logs(frame: &mut Frame<'_>, area: Rect, state: &TuiState) {
    let popup = centered_rect(92, 82, area);
    frame.render_widget(Clear, popup);
    let max_items = popup.height.saturating_sub(2) as usize;
    let items = state
        .events
        .iter()
        .rev()
        .take(max_items)
        .map(|event| ListItem::new(event.as_str()))
        .collect::<Vec<_>>();
    frame.render_widget(
        List::new(items).block(
            Block::default()
                .title(" Runtime logs - Esc/L close ")
                .borders(Borders::ALL),
        ),
        popup,
    );
}

/// Computes a centered terminal area for a dialog.
fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let vertical = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(area);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(vertical[1])[1]
}

/// Formats a runtime event for the observation log: the same facts as the
/// TUI event line, but with full error text, txids, and hashes instead of
/// width-truncated ones. Endpoints are still redacted.
pub(crate) fn event_log_text(event: &RuntimeEvent) -> String {
    match event {
        RuntimeEvent::JobRefreshed {
            generation_id,
            height,
            baton_txid,
            baton_vout,
        } => format!("job g={generation_id} h={height} {baton_txid}:{baton_vout}"),
        RuntimeEvent::StateRefreshFailed { error, consecutive } => {
            format!("refresh failed x{consecutive}: {error}")
        }
        RuntimeEvent::Reconnecting(error) => format!("reconnecting {error}"),
        RuntimeEvent::Reconnected(endpoint) => {
            format!("reconnected {}", redact_endpoint(endpoint))
        }
        RuntimeEvent::EndpointRotated { from, to } => format!(
            "switch {} -> {}",
            redact_endpoint(from),
            redact_endpoint(to)
        ),
        RuntimeEvent::StaleWinner {
            winner_generation,
            current_generation,
        } => format!(
            "stale winner discarded: generation {winner_generation} -> {current_generation}"
        ),
        RuntimeEvent::VerifiedWinner(winner) => format!(
            "winner verified: gen={} nonce={} hash={}",
            winner.generation_id,
            winner.nonce,
            hex::encode(winner.digest)
        ),
        RuntimeEvent::SubmissionAccepted {
            parent_txid,
            child_txid,
        } => format!("submission accepted: parent={parent_txid} reward={child_txid}"),
        RuntimeEvent::DirectRewardAccepted { txid, .. } => {
            format!("direct reward accepted: tx={txid}")
        }
        RuntimeEvent::ClaimWaitsForBlock { txid, height } => {
            format!("claim waits for a block: tx={txid} not final at h={height}")
        }
        RuntimeEvent::Error(error) => format!("error: {error}"),
        RuntimeEvent::NodeDown { reason } => format!("node down, mining from Fulcrum: {reason}"),
        RuntimeEvent::NodeBack { endpoint } => {
            format!("back on your node {}", redact_endpoint(endpoint))
        }
    }
}

/// Removes embedded credentials from a displayed endpoint.
pub(crate) fn redact_endpoint(input: &str) -> String {
    let Some((scheme, rest)) = input.split_once("://") else {
        return input.into();
    };
    match rest.rsplit_once('@') {
        Some((_, host)) => format!("{scheme}://{host}"),
        None => input.into(),
    }
}

/// Truncates display text to fit the available terminal width.
fn shorten(input: &str, max: usize) -> String {
    if input.chars().count() <= max {
        return input.into();
    }
    if max <= 3 {
        return input.chars().take(max).collect();
    }
    let keep = max - 3;
    let head = keep * 2 / 3;
    let tail = keep - head;
    let start: String = input.chars().take(head).collect();
    let end: String = input
        .chars()
        .rev()
        .take(tail)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    format!("{start}...{end}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Returns synthetic GPU devices for interactive setup tests.
    fn test_devices() -> Vec<GpuDevice> {
        vec![
            GpuDevice {
                index: 0,
                name: "Primary CUDA".into(),
                vendor: "NVIDIA".into(),
                vram_bytes: None,
                backend: BackendKind::Cuda,
                detail: String::new(),
                integrated: false,
                ready: true,
                pci: None,
            },
            GpuDevice {
                index: 0,
                name: "Secondary HIP".into(),
                vendor: "AMD".into(),
                vram_bytes: None,
                backend: BackendKind::Hip,
                detail: String::new(),
                integrated: false,
                ready: true,
                pci: None,
            },
        ]
    }

    /// Creates a key event without modifier keys for input tests.
    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Returns synthetic runtime status for dashboard rendering tests.
    pub(super) fn test_snapshot() -> RuntimeSnapshot {
        RuntimeSnapshot {
            state: SupervisorState::Mining,
            host_fee: None,
            gpu_backend: "cuda".into(),
            gpu_device: 0,
            gpus: Vec::new(),
            generation_id: 1,
            network: MiningNetwork::Mainnet,
            fee_scheme: crate::config::MiningToken::Photon
                .fee_policy(MiningNetwork::Mainnet)
                .scheme,
            payout_address: "bitcoincash:qexample".into(),
            endpoint: "wss://example.test".into(),
            height: 1,
            baton_txid: "00".repeat(32),
            baton_vout: 0,
            photon_target_le: String::new(),
            state_checks: 0,
            transient_refresh_failures: 0,
            transport_failures: 0,
            consecutive_refresh_failures: 0,
            source_degraded: false,
            job_changes: 0,
            reconnects: 0,
            endpoint_rotations: 0,
            stale_winners: 0,
            verified_winners: 0,
            pending_winners: 0,
            last_error: None,
            search: Default::default(),
            gpu_telemetry: Default::default(),
            rigs: None,
            job_source: Default::default(),
            started_at: 0,
            token_donation: crate::donation::TokenDonation::from_bps(400),
            donation_default: crate::donation::TokenDonation::from_bps(400),
            next_donation: None,
        }
    }

    /// Renders a setup screen into plain text for assertions.
    fn setup_text(setup: &SetupFlow) -> String {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal.draw(|frame| render_setup(frame, setup)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    }

    fn type_text(setup: &mut SetupFlow, text: &str) {
        for ch in text.chars() {
            setup.handle_key(key(KeyCode::Char(ch)));
        }
    }

    fn chipnet_payout(seed: u8) -> String {
        let public_key = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes([seed; 32]).unwrap(),
        )
        .serialize();
        crate::config::reprefix_p2pkh_payout(
            &crate::reward::p2pkh_cashaddr_from_public_key(&public_key).unwrap(),
            MiningNetwork::Chipnet,
        )
        .unwrap()
    }

    fn setup_for(mode: MiningMode) -> SetupFlow {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        setup.config.set_network(MiningNetwork::Chipnet);
        setup.mode = mode;
        // Start's pot check reads no network in tests.
        setup.pot_reader = |_, _| Ok((10_000, 5));
        setup
    }

    #[test]
    fn preview_token_selection_and_split_setup() {
        let mut setup = setup_for(MiningMode::Gpu);
        setup.step = SetupStep::Token;
        for name in ["06-token-selection", "07-split-setup"] {
            if name == "07-split-setup" {
                setup.split = true;
                setup.advanced_open = true;
                setup.open_settings(SettingsRow::Share(0));
                setup.status_line =
                    "UI preview only. Enter your own matching-network payout in a real session."
                        .into();
            }
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 48)).unwrap();
            terminal.draw(|frame| render_setup(frame, &setup)).unwrap();
            let text = terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect::<String>();
            assert!(text.contains("PHOTON") && text.contains("ELECTRIC"));
            miners::tests::export_preview(name, terminal.backend().buffer());
        }
    }

    #[test]
    fn the_first_screen_offers_gpu_asic_and_running_a_pool() {
        let mut setup = setup_for(MiningMode::Gpu);
        setup.step = SetupStep::Hardware;
        let screen = setup_text(&setup);
        assert!(screen.contains("What do you want to do?"), "{screen}");
        assert!(screen.contains("let other miners mine on your server"));
        for expected in [MiningMode::Asic, MiningMode::Pool, MiningMode::Gpu] {
            setup.handle_key(key(KeyCode::Down));
            assert_eq!(setup.mode, expected);
        }
        setup.handle_key(key(KeyCode::Up));
        assert_eq!(setup.mode, MiningMode::Pool);
    }

    #[test]
    fn an_asic_can_join_a_pool_or_a_p2pool_node() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.open_settings(SettingsRow::Mining);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.asic_mining, AsicMining::JoinPool);
        let rows = setup.settings_rows();
        for row in [
            SettingsRow::PoolKind,
            SettingsRow::PoolAddress,
            SettingsRow::PoolKey,
        ] {
            assert!(rows.contains(&row), "{row:?}");
        }
        assert!(!rows.contains(&SettingsRow::Node));
        assert!(setup_text(&setup).contains("Join a pool"));
        // A P2Pool node to join pays shares to the payout's
        // share address.
        setup.open_settings(SettingsRow::PoolKind);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.pool_kind, PoolKind::P2PoolV2);
        let text = setup_text(&setup);
        assert!(
            text.contains("P2Pool") && !text.contains("coming soon"),
            "{text}"
        );
        setup.config.payout_address = chipnet_payout(2);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert!(setup.status_line.contains("P2Pool node's address"));
        assert_eq!(setup.current_row(), SettingsRow::PoolAddress);
        setup.join_address = "p2pool.example:3361".into();
        setup.join_key = "9auqWEzQDVyLAAnYFbEqV2LDhYMyMEcuBJdJzkWW4GEk2Ss4Dnf".into();
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        let share = crate::tx::p2pool_share_address(&chipnet_payout(2)).unwrap();
        assert_eq!(
            setup.server_setup(),
            Some(ServerSetup::JoinP2Pool {
                address: "p2pool.example:3361".into(),
                key: "9auqWEzQDVyLAAnYFbEqV2LDhYMyMEcuBJdJzkWW4GEk2Ss4Dnf".into(),
                identity: format!("{},p2p={share}", chipnet_payout(2)),
            })
        );
        setup.pool_kind = PoolKind::Normal;
        setup.join_address.clear();
        setup.join_key.clear();
        setup.config.payout_address.clear();
        // The pool's address and key are asked for, then the payout.
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.current_row(), SettingsRow::PoolAddress);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "pool.example:3336");
        setup.handle_key(key(KeyCode::Enter));
        setup.open_settings(SettingsRow::PoolKey);
        setup.handle_key(key(KeyCode::Enter));
        type_text(
            &mut setup,
            "9auqWEzQDVyLAAnYFbEqV2LDhYMyMEcuBJdJzkWW4GEk2Ss4Dnf",
        );
        setup.handle_key(key(KeyCode::Enter));
        setup.config.payout_address = chipnet_payout(2);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.server_setup(),
            Some(ServerSetup::JoinPool {
                address: "pool.example:3336".into(),
                key: "9auqWEzQDVyLAAnYFbEqV2LDhYMyMEcuBJdJzkWW4GEk2Ss4Dnf".into(),
            })
        );
        // Back to solo, the node rows return.
        setup.open_settings(SettingsRow::Mining);
        setup.handle_key(key(KeyCode::Left));
        assert!(setup.settings_rows().contains(&SettingsRow::Node));
        assert_eq!(setup.server_setup(), Some(ServerSetup::Solo));
    }

    #[test]
    fn gpus_can_join_a_gpu_pool_or_farm_as_a_rig() {
        let mut setup = setup_for(MiningMode::Gpu);
        assert!(setup.settings_rows().contains(&SettingsRow::Fulcrum));
        setup.open_settings(SettingsRow::Mining);
        setup.handle_key(key(KeyCode::Right));
        assert!(setup.gpu_join);
        // A rig takes its jobs from its coordinator: no sources of its own.
        let rows = setup.settings_rows();
        assert!(rows.contains(&SettingsRow::PoolAddress) && rows.contains(&SettingsRow::PoolKey));
        assert!(!rows.contains(&SettingsRow::Fulcrum) && !rows.contains(&SettingsRow::Node));
        assert!(setup_text(&setup).contains("Join a GPU pool or farm"));
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup.status_line.contains("coordinator's address"),
            "{}",
            setup.status_line
        );
        // The coordinator's one-line address fills its key too.
        setup.open_settings(SettingsRow::PoolAddress);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "stratum2+tcp://192.168.0.160:3340/KEY");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(
            (setup.join_address.as_str(), setup.join_key.as_str()),
            ("192.168.0.160:3340", "KEY")
        );
        setup.config.payout_address = chipnet_payout(3);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.server_setup(),
            Some(ServerSetup::JoinGpuPool {
                address: "192.168.0.160:3340".into(),
                key: "KEY".into(),
            })
        );
    }

    // What: the ASIC modes' server options live in an Advanced section that
    // opens with Enter on its header; the donation row names BCH's 2:1
    // split, shared by merge-mined tokens' wins, and reaches 0%; the start
    // difficulty halves, doubles and takes a typed value; ports are checked;
    // backup pools need their key; profiles keep every value; and Start lands
    // on a row inside the section when that row is wrong.
    // Look here if: with_advanced, toggle_advanced, open_settings or the
    // Advanced rows change.
    #[test]
    fn the_advanced_section_holds_the_server_options() {
        let mut setup = setup_for(MiningMode::Asic);
        let rows = setup.settings_rows();
        assert!(rows.contains(&SettingsRow::Advanced));
        assert!(!rows.contains(&SettingsRow::Sv1Port));
        setup.open_settings(SettingsRow::Advanced);
        assert!(setup_text(&setup).contains("ports, start difficulty and more"));
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.advanced_open);
        assert_eq!(setup.current_row(), SettingsRow::Advanced);
        for row in [
            SettingsRow::Donation,
            SettingsRow::StartDifficulty,
            SettingsRow::Sv1Port,
            SettingsRow::Sv2Port,
            SettingsRow::Fulcrum,
        ] {
            assert!(setup.settings_rows().contains(&row), "{row:?}");
        }
        // The donation row names itself but shows its rate only once opened.
        let screen = setup_text(&setup);
        assert!(screen.contains("Donation       ▸"), "{screen}");
        assert!(!screen.contains("Show"), "{screen}");
        assert!(!screen.contains("1.00% of BCH"), "{screen}");
        assert!(screen.contains("4,096 (default"), "{screen}");
        // A step key on the unopened row opens it and changes nothing.
        setup.open_settings(SettingsRow::Donation);
        setup.handle_key(key(KeyCode::Left));
        assert!(setup.donation_shown);
        assert_eq!(setup.config.bch_donation.to_string(), "1.00%");
        let screen = setup_text(&setup);
        assert!(
            screen.contains(
                "1.00% of BCH and merge-mined CashTokens (0.67% of rewards and wins · 0.34% of \
                 work)"
            ),
            "{screen}"
        );
        // Enter hides it again; opened, it stops at 1% in every build.
        setup.handle_key(key(KeyCode::Enter));
        assert!(!setup.donation_shown);
        setup.handle_key(key(KeyCode::Enter));
        for _ in 0..3 {
            setup.handle_key(key(KeyCode::Left));
        }
        assert_eq!(setup.config.bch_donation.to_string(), "1.00%");
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.config.bch_donation.to_string(), "1.50%");
        setup.handle_key(key(KeyCode::Left));
        // Closing Advanced closes the donation too.
        setup.toggle_advanced();
        setup.toggle_advanced();
        assert!(!setup.donation_shown);
        // The start difficulty halves, doubles and is typed.
        setup.open_settings(SettingsRow::StartDifficulty);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.start_difficulty, Some(8192));
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.start_difficulty, None, "4096 is the default");
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.start_difficulty, Some(2048));
        // Enter starts the edit with the current value; it is cleared first.
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input.clear();
        type_text(&mut setup, "65,536");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.start_difficulty, Some(65_536));
        assert!(setup_text(&setup).contains("65,536"));
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input.clear();
        type_text(&mut setup, "0");
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup.status_line.contains("1 to 2^48"),
            "{}",
            setup.status_line
        );
        setup.handle_key(key(KeyCode::Esc));
        // Ports: numbers, not 0, and the two must differ.
        setup.open_settings(SettingsRow::Sv1Port);
        for (typed, error) in [
            ("3336", Some("must differ")),
            ("0", Some("1 to 65535")),
            ("3338", None),
        ] {
            setup.handle_key(key(KeyCode::Enter));
            setup.text_input.clear();
            type_text(&mut setup, typed);
            setup.handle_key(key(KeyCode::Enter));
            match error {
                Some(error) => {
                    assert!(setup.status_line.contains(error), "{}", setup.status_line);
                    setup.handle_key(key(KeyCode::Esc));
                }
                None => assert_eq!(setup.sv1_port, 3338),
            }
        }
        let options = setup.server_options();
        assert_eq!(
            (options.sv1_port, options.sv2_port, options.start_difficulty),
            (3338, 3336, Some(65_536))
        );
        // Joining a pool: backup pools need their key; the pool username.
        setup.asic_mining = AsicMining::JoinPool;
        setup.open_settings(SettingsRow::Backups);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "b1.example:3336");
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup.status_line.contains("stratum2+tcp://HOST:PORT/KEY"),
            "{}",
            setup.status_line
        );
        setup.handle_key(key(KeyCode::Esc));
        setup.handle_key(key(KeyCode::Enter));
        type_text(
            &mut setup,
            "stratum2+tcp://b1.example:3336/KEY1 stratum2+tcp://b2.example:3336/KEY2",
        );
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.backups.len(), 2);
        assert!(setup_text(&setup).contains("2, used in order when the pool fails"));
        setup.open_settings(SettingsRow::PoolUser);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "rig-owner");
        setup.handle_key(key(KeyCode::Enter));
        // A profile keeps them, and puts them back.
        setup.join_address = "pool.example:3336".into();
        setup.join_key = "KEY".into();
        let saved = setup.saved_server().unwrap();
        assert_eq!(saved.backups.len(), 2);
        assert_eq!(saved.pool_user.as_deref(), Some("rig-owner"));
        assert_eq!(saved.sv1_port, Some(3338));
        let settings = SavedConfig {
            network: Some("chipnet".into()),
            server: Some(saved.clone()),
            ..SavedConfig::default()
        };
        settings.validate().unwrap();
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        assert_eq!(reopened.server_options(), setup.server_options());
        // An ASIC pool's wrong fee address: Start opens the section at it.
        let mut pool = setup_for(MiningMode::Pool);
        pool.config.payout_address = chipnet_payout(3);
        pool.pool_fee_address = "not-an-address".into();
        pool.open_settings(SettingsRow::Start);
        assert!(!pool.advanced_open);
        pool.handle_key(key(KeyCode::Enter));
        assert!(pool.advanced_open);
        assert_eq!(pool.current_row(), SettingsRow::FeeAddress);
    }

    // What: Join a pool's SV2 door row shows only for the pool join
    // (`--upstream`): < > open and close the door, which then passes
    // --listen so SV2 devices connect through it to the remote pool, and
    // Enter edits its port. The door opens only on a port other than the
    // SV1 port's, and a profile keeps it and puts it back.
    // Look here if: the SV2 door row, `joins_remote_pool`, or the listen
    // gate of `asic_serve_command` change.
    #[test]
    fn join_a_pool_opens_its_sv2_door_when_the_setup_asks() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.asic_mining = AsicMining::JoinPool;
        setup.join_address = "pool.example:3336".into();
        setup.join_key = "KEY".into();
        setup.advanced_open = true;
        let listen = |setup: &SetupFlow| match asic_serve_command(
            &setup.server_setup().unwrap(),
            &setup.server_options(),
        ) {
            Some(crate::cli::StratumV2Command::Serve { listen, .. }) => listen,
            other => panic!("not an ASIC server: {other:?}"),
        };
        // The row is here and the door closed: the adapter passes no
        // --listen, and a solo setup's row edits its port alone.
        let rows = setup.settings_rows();
        assert!(rows.contains(&SettingsRow::Sv1Port));
        assert!(rows.contains(&SettingsRow::Sv2Port));
        setup.open_settings(SettingsRow::Sv2Port);
        let screen = tall_text(&setup);
        assert!(screen.contains("SV2 door"), "{screen}");
        assert!(
            screen.contains("off; SV2 devices do not connect here"),
            "{screen}"
        );
        assert!(listen(&setup).is_none());
        assert_eq!(
            settings_kind(&setup, SettingsRow::Sv2Port),
            ItemKind::Cycle {
                enter: Some("Edit")
            }
        );
        assert_eq!(
            settings_kind(&setup_for(MiningMode::Asic), SettingsRow::Sv2Port),
            ItemKind::Text
        );
        // Left/Right open and close the door, which passes --listen.
        setup.handle_key(key(KeyCode::Right));
        assert!(setup.sv2_door);
        assert!(listen(&setup).is_some());
        assert!(tall_text(&setup).contains("on, port 3336"));
        setup.handle_key(key(KeyCode::Left));
        assert!(!setup.sv2_door && listen(&setup).is_none());
        // The port may take the SV1 port's while the door is closed...
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input.clear();
        type_text(&mut setup, "3333");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.sv2_port, 3333);
        // ...but the door then refuses to open.
        setup.handle_key(key(KeyCode::Right));
        assert!(!setup.sv2_door);
        assert!(
            setup.status_line.contains("must differ"),
            "{}",
            setup.status_line
        );
        // Back on its own port, the door opens and a profile keeps it.
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input.clear();
        type_text(&mut setup, "3336");
        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Right));
        assert!(setup.sv2_door && listen(&setup).is_some());
        let saved = setup.saved_server().unwrap();
        assert!(saved.sv2_door);
        SavedConfig {
            network: Some("chipnet".into()),
            server: Some(saved.clone()),
            ..SavedConfig::default()
        }
        .validate()
        .unwrap();
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        assert!(reopened.sv2_door);
        assert!(listen(&reopened).is_some());
        // Under Job Declaration the server builds the jobs and binds its
        // SV2 port, so the row is the plain SV2 port again.
        setup.job_declaration = Some(crate::config::SavedDeclaration::Full);
        assert_eq!(settings_kind(&setup, SettingsRow::Sv2Port), ItemKind::Text);
    }

    // What: which setups pass --listen: every mode that serves work of
    // its own (solo, a public pool, a pool's P2Pool, Job Declaration at a
    // pool or a P2Pool node) on the SV2 port on every interface; a join
    // that only relays (a pool, a P2Pool node, your own P2Pool node)
    // only once its door is open, and your own P2Pool node never, even
    // with a door left set from a pool join.
    // Why: an explicit --listen opens a door wherever the server relays,
    // so passing it where nobody asked binds an SV2 port on every
    // interface; and a Job Declaration join that lost it would serve its
    // SV2 devices on 127.0.0.1:3336 only.
    // Look here if: a setup's SV2 port binds without being asked to, or a
    // serving mode stops binding it.
    #[test]
    fn only_serving_modes_and_an_open_door_pass_the_sv2_port() {
        let fee: crate::donation::bch::BchDonation = "1".parse().unwrap();
        let listen = |server: &ServerSetup, door: bool, declaring: bool| {
            let options = ServerOptions {
                sv2_port: 3344,
                sv2_door: door,
                job_declaration: declaring.then_some(crate::config::SavedDeclaration::Full),
                ..ServerOptions::default()
            };
            match asic_serve_command(server, &options) {
                Some(crate::cli::StratumV2Command::Serve { listen, .. }) => listen,
                other => panic!("not an ASIC server: {other:?}"),
            }
        };
        let port = Some(std::net::SocketAddr::from(([0, 0, 0, 0], 3344)));
        let join_pool = ServerSetup::JoinPool {
            address: "pool.example:3336".into(),
            key: "KEY".into(),
        };
        let join_p2pool = ServerSetup::JoinP2Pool {
            address: "p2pool.example:3361".into(),
            key: "KEY".into(),
            identity: "bchtest:q…,p2p=tp2pool:…".into(),
        };
        let public = ServerSetup::Public {
            fee,
            mode: crate::donation::bch::FeeMode::Coinbase,
            address: None,
            tag: None,
        };
        let p2pool_pool = ServerSetup::P2PoolPool {
            fee,
            address: None,
            tag: None,
            standalone: false,
        };
        for serving in [&ServerSetup::Solo, &public, &p2pool_pool] {
            assert_eq!(listen(serving, false, false), port, "{serving:?}");
        }
        for join in [&join_pool, &join_p2pool] {
            assert_eq!(listen(join, false, false), None, "{join:?}");
            assert_eq!(listen(join, true, false), port, "{join:?}");
            assert_eq!(listen(join, false, true), port, "{join:?}");
        }
        assert_eq!(listen(&ServerSetup::OwnP2Pool, false, false), None);
        assert_eq!(listen(&ServerSetup::OwnP2Pool, true, false), None);
    }

    // What: serving templates is an Advanced row of solo and ASIC-pool
    // setups, off by default; Left/Right or Enter turns it on at the
    // network's template port (48442 on Chipnet) and off; it cannot take the
    // SV1 or SV2 port, which then cannot take it either; a profile keeps it,
    // and a joining profile never does.
    // Look here if: toggle_templates or the Templates row changes.
    #[test]
    fn serving_templates_is_an_advanced_row_saved_with_the_profile() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.open_settings(SettingsRow::Templates);
        assert!(setup.advanced_open);
        assert!(setup_text(&setup).contains("off; SV2 pools and P2Pool"));
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.template_port, Some(48442));
        assert!(setup_text(&setup).contains("on, port 48442"));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.template_port, None);
        setup.sv2_port = 48442;
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.template_port, None);
        assert!(
            setup
                .status_line
                .contains("Port 48442 is the SV1 or SV2 port"),
            "{}",
            setup.status_line
        );
        setup.sv2_port = 3336;
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.template_port, Some(48442));
        setup.open_settings(SettingsRow::Sv1Port);
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input.clear();
        type_text(&mut setup, "48442");
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup.status_line.contains("serves templates"),
            "{}",
            setup.status_line
        );
        setup.handle_key(key(KeyCode::Esc));
        assert_eq!(setup.server_options().template_port, Some(48442));
        let saved = setup.saved_server().unwrap();
        assert_eq!(saved.tp_port, Some(48442));
        SavedConfig {
            network: Some("chipnet".into()),
            server: Some(saved.clone()),
            ..SavedConfig::default()
        }
        .validate()
        .unwrap();
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        assert_eq!(reopened.template_port, Some(48442));
        let pool = setup_for(MiningMode::Pool);
        assert!(pool.with_advanced(Vec::new(), Vec::new()).len() >= 3);
        let mut pool = pool;
        pool.advanced_open = true;
        assert!(pool.settings_rows().contains(&SettingsRow::Templates));
        setup.asic_mining = AsicMining::JoinPool;
        setup.join_address = "pool.example:3336".into();
        setup.join_key = "KEY".into();
        assert!(!setup.settings_rows().contains(&SettingsRow::Templates));
        assert_eq!(setup.saved_server().unwrap().tp_port, None);
    }

    // What: ZMQ block notices are an Advanced row of solo, ASIC-pool and
    // Job Declaration setups: bitcoin.conf's by default, off with Left/Right,
    // or a typed tcp:// endpoint on this computer or the home network (a
    // public one is refused); a profile keeps it, a plain joining profile
    // never does.
    // Look here if: the NodeZmq row or its saving changes.
    #[test]
    fn block_notices_are_an_advanced_row_saved_with_the_profile() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.open_settings(SettingsRow::NodeZmq);
        assert!(setup.advanced_open);
        assert!(setup_text(&setup).contains("from bitcoin.conf (zmqpubhashblock)"));
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.node_zmq, "off");
        assert_eq!(setup.server_options().node_zmq.as_deref(), Some("off"));
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.server_options().node_zmq, None);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "tcp://8.8.8.8:28332");
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup.status_line.contains("home network"),
            "{}",
            setup.status_line
        );
        setup.text_input.clear();
        type_text(&mut setup, "tcp://192.168.0.55:28332");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.editing, None);
        assert!(setup_text(&setup)
            .contains("tcp://192.168.0.55:28332: new blocks reach devices at once"));
        let saved = setup.saved_server().unwrap();
        assert_eq!(saved.node_zmq.as_deref(), Some("tcp://192.168.0.55:28332"));
        SavedConfig {
            network: Some("chipnet".into()),
            server: Some(saved.clone()),
            ..SavedConfig::default()
        }
        .validate()
        .unwrap();
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        assert_eq!(reopened.node_zmq, "tcp://192.168.0.55:28332");
        let mut pool = setup_for(MiningMode::Pool);
        pool.advanced_open = true;
        assert!(pool.settings_rows().contains(&SettingsRow::NodeZmq));
        setup.asic_mining = AsicMining::JoinPool;
        setup.join_address = "pool.example:3336".into();
        setup.join_key = "KEY".into();
        assert!(!setup.settings_rows().contains(&SettingsRow::NodeZmq));
        assert_eq!(setup.saved_server().unwrap().node_zmq, None);
        setup.job_declaration = Some(crate::config::SavedDeclaration::Full);
        assert!(setup.settings_rows().contains(&SettingsRow::NodeZmq));
        assert_eq!(
            setup.saved_server().unwrap().node_zmq.as_deref(),
            Some("tcp://192.168.0.55:28332")
        );
    }

    /// The serve command's Job Declaration, accepted modes and
    /// fallback pools, and its pools.
    #[allow(clippy::type_complexity)]
    fn serve_parts(
        setup: &SetupFlow,
    ) -> (
        Vec<String>,
        Option<crate::cli::JobDeclarationMode>,
        Option<crate::cli::AcceptJobDeclaration>,
        Vec<String>,
    ) {
        match asic_serve_command(&setup.server_setup().unwrap(), &setup.server_options()) {
            Some(crate::cli::StratumV2Command::Serve {
                upstream,
                job_declaration,
                accept_job_declaration,
                fallback_pool,
                ..
            }) => (
                upstream,
                job_declaration,
                accept_job_declaration,
                fallback_pool,
            ),
            other => panic!("not an ASIC server: {other:?}"),
        }
    }

    // What: Join a pool's "Your templates" row (Advanced) turns Job
    // Declaration off, to Full-Template and to Coinbase-only; while it is on,
    // the BCH node row follows it, and Start needs a valid payout address, no
    // other username at the pool, and a node. A profile keeps the mode, and
    // the server starts with `--job-declaration`; other modes never do.
    // Look here if: the JobDeclaration row, its Start checks or
    // asic_serve_command change.
    #[test]
    fn join_a_pool_can_declare_its_own_templates() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.asic_mining = AsicMining::JoinPool;
        setup.join_address = "pool.example:3336".into();
        setup.join_key = "KEY".into();
        setup.config.payout_address = chipnet_payout(3);
        setup.open_settings(SettingsRow::JobDeclaration);
        // A main row now, under the pool type.
        assert!(!setup.advanced_open);
        assert!(setup_text(&setup).contains("off; devices mine the pool's own jobs"));
        assert!(!setup.settings_rows().contains(&SettingsRow::Node));
        assert_eq!(serve_parts(&setup).1, None);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(
            setup.job_declaration,
            Some(crate::config::SavedDeclaration::Full)
        );
        assert_eq!(setup.current_row(), SettingsRow::JobDeclaration);
        // The node remains a main row, before the common network selector.
        let rows = setup.settings_rows();
        let advanced = rows
            .iter()
            .position(|row| *row == SettingsRow::Advanced)
            .unwrap();
        assert_eq!(rows[advanced - 2], SettingsRow::Node);
        assert_eq!(rows[advanced - 1], SettingsRow::Network);
        assert!(setup_text(&setup).contains("full template: your node's templates"));
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(
            setup.job_declaration,
            Some(crate::config::SavedDeclaration::Coinbase)
        );
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(
            setup.job_declaration,
            Some(crate::config::SavedDeclaration::FullRequired)
        );
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(
            setup.job_declaration,
            Some(crate::config::SavedDeclaration::CoinbaseRequired)
        );
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.job_declaration, None);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(
            setup.job_declaration,
            Some(crate::config::SavedDeclaration::Full)
        );
        // Start: another username at the pool, then no node.
        setup.pool_user = "rig-owner".into();
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.current_row(), SettingsRow::PoolUser);
        assert!(
            setup.status_line.contains("clear the pool username"),
            "{}",
            setup.status_line
        );
        setup.pool_user.clear();
        setup.config.node_url = None;
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Connections);
        assert!(
            setup.status_line.contains("from your own BCH node"),
            "{}",
            setup.status_line
        );
        setup.config.node_url = Some("http://user:pass@127.0.0.1:48332".into());
        setup.config.payout_address = "bchtest:not-an-address".into();
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.current_row(), SettingsRow::Address);
        setup.config.payout_address = chipnet_payout(3);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        // The server declares to the pool; a profile keeps the mode.
        let (upstream, declaring, accepting, fallbacks) = serve_parts(&setup);
        assert_eq!(upstream, ["stratum2+tcp://pool.example:3336/KEY"]);
        assert_eq!(declaring, Some(crate::cli::JobDeclarationMode::Full));
        assert_eq!((accepting, fallbacks.len()), (None, 0));
        let saved = setup.saved_server().unwrap();
        assert_eq!(
            saved.job_declaration,
            Some(crate::config::SavedDeclaration::Full)
        );
        SavedConfig {
            network: Some("chipnet".into()),
            server: Some(saved.clone()),
            ..SavedConfig::default()
        }
        .validate()
        .unwrap();
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        assert_eq!(reopened.server_options(), setup.server_options());
        // Solo mining never declares, nor saves it.
        setup.asic_mining = AsicMining::Solo;
        assert!(!setup.settings_rows().contains(&SettingsRow::JobDeclaration));
        assert_eq!(setup.saved_server().unwrap().job_declaration, None);
        assert_eq!(serve_parts(&setup).1, None);
    }

    // What: ASIC solo's "Fallback pools" row (Advanced) takes up to 8 pools,
    // each a one-line SV2 address with its key, in order; a profile keeps
    // them and the server starts with them as `--fallback-pool`; joining
    // never does.
    // Look here if: the FallbackPools row, pool_list or asic_serve_command
    // change.
    #[test]
    fn solo_mining_can_fall_back_on_pools() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.open_settings(SettingsRow::FallbackPools);
        assert!(setup.advanced_open);
        assert!(setup_text(&setup).contains("none; paste stratum2+tcp://HOST:PORT/KEY"));
        for (typed, error) in [
            ("fallback.example:3336", "give each fallback pool as"),
            (
                &"stratum2+tcp://f.example:3336/KEY ".repeat(9)[..],
                "use at most 8 fallback pools",
            ),
        ] {
            setup.handle_key(key(KeyCode::Enter));
            setup.text_input.clear();
            type_text(&mut setup, typed);
            setup.handle_key(key(KeyCode::Enter));
            assert!(setup.status_line.contains(error), "{}", setup.status_line);
            setup.handle_key(key(KeyCode::Esc));
        }
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input.clear();
        type_text(
            &mut setup,
            "stratum2+tcp://a.example:3336/KEY1, stratum2+tcp://b.example:3336/KEY2",
        );
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.fallback_pools.len(), 2);
        assert!(setup_text(&setup).contains("2, used in order while your node gives no work"));
        let (upstream, declaring, _, fallbacks) = serve_parts(&setup);
        assert!(upstream.is_empty() && declaring.is_none());
        assert_eq!(
            fallbacks,
            [
                "stratum2+tcp://a.example:3336/KEY1",
                "stratum2+tcp://b.example:3336/KEY2"
            ]
        );
        let saved = setup.saved_server().unwrap();
        assert_eq!(saved.fallback_pools.len(), 2);
        SavedConfig {
            network: Some("chipnet".into()),
            server: Some(saved.clone()),
            ..SavedConfig::default()
        }
        .validate()
        .unwrap();
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        assert_eq!(reopened.fallback_pools, setup.fallback_pools);
        // Joining a pool uses its backup pools instead.
        setup.asic_mining = AsicMining::JoinPool;
        setup.join_address = "pool.example:3336".into();
        setup.join_key = "KEY".into();
        assert!(!setup.settings_rows().contains(&SettingsRow::FallbackPools));
        assert!(setup.saved_server().unwrap().fallback_pools.is_empty());
        assert!(serve_parts(&setup).3.is_empty());
    }

    // What: an ASIC pool's "Miner templates" row (Advanced) accepts miners'
    // own templates in both modes, Full-Template only or Coinbase-only only,
    // off by default; a profile keeps it and the server starts with
    // `--accept-job-declaration`; a GPU pool has no such row.
    // Look here if: the AcceptJd row or asic_serve_command change.
    #[test]
    fn an_asic_pool_can_accept_its_miners_templates() {
        use crate::config::SavedAccept;
        let mut setup = setup_for(MiningMode::Pool);
        setup.open_settings(SettingsRow::AcceptJd);
        assert!(setup.advanced_open);
        assert!(setup_text(&setup).contains("off; miners mine your node's templates"));
        assert_eq!(serve_parts(&setup).2, None);
        for expected in [
            Some(SavedAccept::Both),
            Some(SavedAccept::Full),
            Some(SavedAccept::Coinbase),
            None,
        ] {
            setup.handle_key(key(KeyCode::Right));
            assert_eq!(setup.accept_jd, expected);
        }
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.accept_jd, Some(SavedAccept::Coinbase));
        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.accept_jd, Some(SavedAccept::Both));
        assert!(setup_text(&setup).contains("full template and coinbase only"));
        assert_eq!(
            serve_parts(&setup).2,
            Some(crate::cli::AcceptJobDeclaration::Both)
        );
        let saved = setup.saved_server().unwrap();
        assert_eq!(saved.accept_job_declaration, Some(SavedAccept::Both));
        SavedConfig {
            network: Some("chipnet".into()),
            server: Some(saved.clone()),
            ..SavedConfig::default()
        }
        .validate()
        .unwrap();
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        assert_eq!(reopened.accept_jd, Some(SavedAccept::Both));
        setup.pool_target = 1;
        assert!(!setup.settings_rows().contains(&SettingsRow::AcceptJd));
        assert_eq!(setup.saved_server().unwrap().accept_job_declaration, None);
        assert!(
            asic_serve_command(&setup.server_setup().unwrap(), &setup.server_options()).is_none()
        );
    }

    /// Two ASIC-exclusive tokens, the second keeping the block
    /// version fixed and taking at least 4%.
    fn two_asic_tokens(_: MiningNetwork) -> Vec<AsicToken> {
        vec![
            AsicToken {
                name: "Pickaxe ASIC test token",
                donation_default: crate::donation::TokenDonation::from_bps(150),
                fixed_version: false,
            },
            AsicToken {
                name: "Fixed test token",
                donation_default: crate::donation::TokenDonation::from_bps(400),
                fixed_version: true,
            },
        ]
    }

    // What: with no ASIC-exclusive token registered, the ASIC targets list,
    // the Token row and the Start line say none is deployed on the network,
    // and Start refuses; with tokens, the list names them, the Token row
    // cycles through them, and a fixed-version token carries its warning.
    // Look here if: the token list or its texts change.
    #[test]
    fn asic_exclusive_lists_tokens_and_explains_when_none() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.step = SetupStep::Token;
        setup.asic_target = 1;
        let screen = setup_text(&setup);
        assert!(
            screen.contains("Your ASICs mine one token instead of BCH"),
            "{screen}"
        );
        assert!(
            screen.contains("None is deployed on Chipnet yet."),
            "{screen}"
        );
        setup.handle_key(key(KeyCode::Enter));
        let rows = setup.settings_rows();
        assert!(rows.contains(&SettingsRow::AsicToken));
        assert!(!rows.contains(&SettingsRow::Node) && !rows.contains(&SettingsRow::Mining));
        let screen = setup_text(&setup);
        assert!(screen.contains("none deployed on Chipnet yet"), "{screen}");
        assert!(
            screen.contains("Start (no ASIC-exclusive token is deployed yet)"),
            "{screen}"
        );
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(
            setup.status_line,
            "No ASIC-exclusive token is deployed on Chipnet yet; choose BCH."
        );
        assert_eq!(setup.server_options().asic_token, None);
        // Tokens: listed, chosen with Left/Right, the fixed one warned about.
        setup.asic_tokens = two_asic_tokens;
        setup.step = SetupStep::Token;
        let screen = setup_text(&setup);
        assert!(
            screen.contains("2 available: Pickaxe ASIC test token, Fixed test token"),
            "{screen}"
        );
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup_text(&setup).contains("Start the ASIC token server"));
        setup.open_settings(SettingsRow::AsicToken);
        assert!(setup_text(&setup).contains(&format!("{:<14} Pickaxe ASIC test token", "Token")));
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.chosen_asic_token().unwrap().name, "Fixed test token");
        assert!(setup_text(&setup).contains("keeps the block version fixed"));
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(
            setup.chosen_asic_token().unwrap().name,
            "Pickaxe ASIC test token"
        );
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.chosen_asic_token().unwrap().name, "Fixed test token");
        // BCH again: no token goes to the server.
        setup.asic_target = 0;
        assert_eq!(setup.server_options().asic_token, None);
    }

    // What: the token's donation row starts at the token's default (or the
    // saved value) and moves in 0.5% steps, down to 0% (2026-10-24); the
    // profile saves only a value other than the default, measured against
    // the token's own default rather than the GPU token's.
    // Look here if: asic_token_donation, the TokenDonation row or
    // profile_settings change.
    #[test]
    fn token_donation_row_moves_from_the_token_default_down_to_zero() {
        use crate::donation::TokenDonation;
        let mut setup = setup_for(MiningMode::Asic);
        setup.asic_tokens = two_asic_tokens;
        setup.asic_target = 1;
        setup.config.payout_address = chipnet_payout(3);
        setup.open_settings(SettingsRow::TokenDonation);
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.advanced_open);
        assert!(
            setup_text(&setup)
                .contains("1.50% of Pickaxe ASIC test token mining work (default 1.50%)"),
            "{}",
            setup_text(&setup)
        );
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(
            setup.config.token_donation,
            Some(TokenDonation::from_bps(100))
        );
        assert_eq!(
            setup.profile_settings().token_donation_bps,
            Some(TokenDonation::from_bps(100))
        );
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.profile_settings().token_donation_bps, None);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(
            setup.config.token_donation,
            Some(TokenDonation::from_bps(200))
        );
        assert!(setup_text(&setup).contains("2.00% of Pickaxe ASIC test token"));
        let settings = setup.profile_settings();
        assert_eq!(
            settings.token_donation_bps,
            Some(TokenDonation::from_bps(200))
        );
        assert_eq!(
            settings.server.as_ref().unwrap().asic_token.as_deref(),
            Some("Pickaxe ASIC test token")
        );
        // A token with a 4% default keeps the chosen 2%, and goes to 0%.
        setup.asic_token = 1;
        assert!(
            setup_text(&setup).contains("2.00% of Fixed test token mining work (default 4.00%)"),
            "{}",
            setup_text(&setup)
        );
        for _ in 0..5 {
            setup.handle_key(key(KeyCode::Left));
        }
        assert_eq!(
            setup.config.token_donation,
            Some(TokenDonation::from_bps(0))
        );
        assert_eq!(
            setup.profile_settings().token_donation_bps,
            Some(TokenDonation::from_bps(0))
        );
    }

    // What: mining a token instead of BCH needs a payout address and no
    // node; the server starts with `--asic-token NAME` and never serves
    // templates or falls back on pools in that mode, even with those set
    // for BCH; a profile keeps the token and reopens on it.
    // Look here if: the token's Start check, asic_serve_command or the
    // saved token change.
    // ELECTRIC is a GPU token whose setup makes and shows the
    // fee pot (address, QR code, saved recovery key) before mining starts,
    // and saves no profile.
    // What: the fee pot's QR code is only ever drawn whole. The settings
    // page's side panel shows the balance and address first and the QR code
    // only when it fits; F shows the pot full-screen, with the largest whole
    // QR code the terminal holds, and F, Esc or Enter go back.
    // Why: in an 80x24 or 100x30 window the side panel cut or wrapped the
    // QR code, which then could not be scanned, and hid the balance.
    // Look here if: render_electric_pot(_full) or the settings keys change.
    #[test]
    fn the_fee_pot_qr_is_always_whole_and_f_shows_it_full_screen() {
        let dir =
            std::env::temp_dir().join(format!("pickaxe-pot-view-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut setup = setup_for(MiningMode::Gpu);
        setup.profile_path = Some(dir.join("config.profiles.json"));
        setup.step = SetupStep::Token;
        type_text(&mut setup, "elec");
        setup.handle_key(key(KeyCode::Enter));
        setup.config.payout_address = chipnet_payout(5);
        setup.refresh_electric_pot();
        if let Some((_, Ok(pot))) = setup.electric_pot.as_mut() {
            pot.checking = false;
        }
        setup.pot_balance = Some(Ok((2832, 0)));
        let pot = setup.electric_pot.clone().unwrap().1.unwrap();
        let large = crate::electric::ui::qr_lines_large(&pot.address).unwrap();
        let draw = |setup: &SetupFlow, width: u16, height: u16| {
            let mut terminal =
                Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
            terminal.draw(|frame| render_setup(frame, setup)).unwrap();
            let buffer = terminal.backend().buffer().clone();
            (0..height)
                .map(|y| {
                    (0..width)
                        .map(|x| buffer[(x, y)].symbol().to_owned())
                        .collect::<String>()
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        let whole =
            |screen: &str, qr: &[String]| qr.iter().all(|row| screen.contains(row.as_str()));
        // Small window: no cut QR code in the side panel, the balance and
        // the address first, and the way to the whole one.
        let screen = draw(&setup, 80, 24);
        assert!(!screen.contains('▀') && !screen.contains('▄'), "{screen}");
        for expected in [
            "Balance: 2832 sats · pays no claim yet",
            &pot.address[..30],
            "[F] shows the QR code full-screen",
            "[F] pot QR  [Esc] back",
        ] {
            assert!(screen.contains(expected), "{expected}: {screen}");
        }
        // The keys fit one footer row, so a status line still shows.
        setup.status_line = "The fee pot cannot pay a claim yet.".into();
        let screen = draw(&setup, 80, 24);
        assert!(
            screen.contains("The fee pot cannot pay a claim yet."),
            "{screen}"
        );
        setup.status_line.clear();
        // Large enough: the whole QR code in the side panel.
        assert!(whole(&draw(&setup, 120, 50), &pot.qr));
        // F: full-screen, whole at 80x24 and 100x30, the large one when it fits.
        setup.handle_key(key(KeyCode::Char('f')));
        assert!(setup.pot_view);
        for (width, height) in [(80, 24), (100, 30)] {
            let screen = draw(&setup, width, height);
            assert!(whole(&screen, &pot.qr), "{width}x{height}: {screen}");
            assert!(screen.contains("Balance: 2832 sats"), "{screen}");
            assert!(screen.contains("scan to fund"), "{screen}");
        }
        assert!(whole(&draw(&setup, 200, 60), &large));
        // Other keys wait; F, Esc or Enter go back to the same row.
        let row = setup.settings_row;
        setup.handle_key(key(KeyCode::Down));
        assert!(setup.pot_view && setup.settings_row == row);
        setup.handle_key(key(KeyCode::Esc));
        assert!(!setup.pot_view && setup.step == SetupStep::Settings);
        setup.handle_key(key(KeyCode::Char('F')));
        setup.handle_key(key(KeyCode::Enter));
        assert!(!setup.pot_view);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn electric_setup_shows_the_fee_pot_to_fund_and_saves_its_profile() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-electric-setup-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut setup = setup_for(MiningMode::Gpu);
        setup.profile_path = Some(dir.join("config.profiles.json"));
        setup.step = SetupStep::Token;
        let screen = setup_text(&setup);
        assert!(screen.contains("> PHOTON  GPU  available"), "{screen}");
        assert!(screen.contains("  ELECTRIC  GPU  available"), "{screen}");
        type_text(&mut setup, "elec");
        assert!(setup.matching_tokens().is_empty() && setup.electric_listed());
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.electric);
        assert_eq!(setup.step, SetupStep::Settings);
        assert_eq!(
            setup.settings_rows(),
            vec![
                SettingsRow::Token,
                SettingsRow::Gpu,
                SettingsRow::Address,
                SettingsRow::Intensity,
                SettingsRow::Fulcrum,
                SettingsRow::Node,
                SettingsRow::Network,
                SettingsRow::Advanced,
                SettingsRow::ProfileName,
                SettingsRow::Start
            ]
        );
        let screen = setup_text(&setup);
        assert!(screen.contains("· ELECTRIC"), "{screen}");
        assert!(screen.contains("Enter your payout address."), "{screen}");
        // No pot and no start without a payout address.
        setup.refresh_electric_pot();
        assert!(setup.electric_pot.is_none());
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        // With one, the pot and its key are made once, beside the
        // configuration, where the mining session finds them.
        setup.config.payout_address = chipnet_payout(5);
        setup.refresh_electric_pot();
        let pot = setup.electric_pot.clone().unwrap().1.unwrap();
        assert!(pot.address.starts_with("bchtest:p"), "{}", pot.address);
        assert!(pot.key.exists() && pot.key.parent() == Some(dir.as_path()));
        assert_eq!(
            crate::electric::miner::default_pot(&setup.config, &dir.join("config.json")).unwrap(),
            (pot.address.clone(), pot.key.clone())
        );
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 45)).unwrap();
        terminal.draw(|frame| render_setup(frame, &setup)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for expected in [
            " ELECTRIC fee pot ",
            "Send plain BCH here from your wallet.",
            &pot.address[..36],
            "Refund key: ",
            "only it can refund the pot",
            "Reading its balance…",
            "▀",
        ] {
            assert!(screen.contains(expected), "{expected}: {screen}");
        }
        // The balance is read while the pot shows, not only at
        // Start.
        assert!(setup.watching_pot());
        setup.pot_reader = |_, _| Ok((5_000, 3));
        setup.poll_pot_balance();
        let deadline = Instant::now() + Duration::from_secs(5);
        while setup.pot_balance.is_none() {
            assert!(
                Instant::now() < deadline,
                "the pot's balance was never read"
            );
            std::thread::sleep(Duration::from_millis(5));
            setup.poll_pot_balance();
        }
        assert_eq!(setup.pot_balance, Some(Ok((5_000, 3))));
        terminal.draw(|frame| render_setup(frame, &setup)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            screen.contains("Balance: 5000 sats · pays 3 claims"),
            "{screen}"
        );
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        // Its profile keeps ELECTRIC beside it.
        let choices = setup.profile_choices();
        assert!(choices.electric && choices.split.is_empty());
        assert_eq!(choices.token_label().as_deref(), Some("ELECTRIC"));
        assert_eq!(setup.profile_settings().server, None);
        // Choosing PHOTON again mines PHOTON.
        setup.step = SetupStep::Token;
        setup.token_input.clear();
        setup.token_selected = 0;
        setup.handle_key(key(KeyCode::Enter));
        assert!(!setup.electric);
        assert_ne!(setup.settings_rows()[2], SettingsRow::Address);
        std::fs::remove_dir_all(dir).unwrap();
    }

    // The hash split follows the GPU tokens. Its rows give each
    // token a share in 5% steps, never past 100% in all; with ELECTRIC in
    // it the fee pot is made and shown, and Start reads the pot's balance:
    // an empty pot warns once, then the next press starts.
    #[test]
    fn hash_split_setup_shares_the_gpus_and_checks_the_fee_pot_before_mining() {
        use crate::hash_split::SplitToken;
        let photon = SplitToken::Gpu(crate::config::MiningToken::Photon);
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-split-setup-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut setup = setup_for(MiningMode::Gpu);
        setup.profile_path = Some(dir.join("config.profiles.json"));
        setup.step = SetupStep::Token;
        let screen = setup_text(&setup);
        assert!(
            screen.contains("  Hash split  GPU  share the GPUs between PHOTON and ELECTRIC"),
            "{screen}"
        );
        setup.handle_key(key(KeyCode::Down));
        setup.handle_key(key(KeyCode::Down));
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.split && !setup.electric);
        assert_eq!(
            setup.settings_rows(),
            vec![
                SettingsRow::Token,
                SettingsRow::Gpu,
                SettingsRow::Address,
                SettingsRow::Share(0),
                SettingsRow::Share(1),
                SettingsRow::Fulcrum,
                SettingsRow::Node,
                SettingsRow::Network,
                SettingsRow::Advanced,
                SettingsRow::ProfileName,
                SettingsRow::Start
            ]
        );
        // A share stays put until Enter opens it, so a stray key cannot
        // move the split.
        setup.open_settings(SettingsRow::Share(0));
        assert!(setup_text(&setup).contains("50%   [Enter] change"));
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.shares().get(photon), 50);
        assert_eq!(setup.status_line, "Press Enter to change the split.");
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup_text(&setup).contains("50%   < >  5% steps · [Enter] done"));
        // 50/50 at first, so PHOTON cannot go up until ELECTRIC goes down.
        setup.handle_key(key(KeyCode::Right));
        assert!(setup.status_line.contains("100%"), "{}", setup.status_line);
        setup.open_settings(SettingsRow::Share(1));
        setup.handle_key(key(KeyCode::Enter));
        for _ in 0..6 {
            setup.handle_key(key(KeyCode::Left));
        }
        setup.open_settings(SettingsRow::Share(0));
        setup.handle_key(key(KeyCode::Enter));
        for _ in 0..6 {
            setup.handle_key(key(KeyCode::Right));
        }
        let shares = setup.shares();
        assert_eq!(
            (shares.get(photon), shares.get(SplitToken::Electric)),
            (80, 20)
        );
        // Enter keeps the share and locks it again; Esc closes an open share
        // without leaving the settings, and moving away closes it too.
        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.shares().get(photon), 80);
        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Esc));
        assert_eq!(setup.step, SetupStep::Settings);
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.shares().get(photon), 80);
        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Down));
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.shares().get(SplitToken::Electric), 20);
        let screen = setup_text(&setup);
        for expected in [
            "· hash split",
            &format!("{}{}  80%", "█".repeat(16), "░".repeat(4)),
            &format!("{}{}  20%", "█".repeat(4), "░".repeat(16)),
            "100% of the GPUs' time in all · 0% idle",
            " ELECTRIC fee pot ",
            "Enter your payout address.",
        ] {
            assert!(screen.contains(expected), "{expected}: {screen}");
        }
        // No start without a payout address; then an empty pot warns once.
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        setup.config.payout_address = chipnet_payout(6);
        setup.refresh_electric_pot();
        assert!(setup.electric_pot.as_ref().unwrap().1.is_ok());
        setup.pot_reader = |_, _| Ok((500, 0));
        // Start without an address moved to the address row.
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert!(
            setup
                .status_line
                .contains("the other tokens mine ELECTRIC's share"),
            "{}",
            setup.status_line
        );
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(150, 45)).unwrap();
        terminal.draw(|frame| render_setup(frame, &setup)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(
            screen.contains("Balance: 500 sats · pays no claim yet"),
            "{screen}"
        );
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        // A funded pot starts at once.
        setup.pot_warned = None;
        setup.pot_reader = |_, _| Ok((8_000, 3));
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        // With ELECTRIC at 0% the split mines PHOTON alone: no pot to check.
        setup.open_settings(SettingsRow::Share(1));
        setup.handle_key(key(KeyCode::Enter));
        for _ in 0..4 {
            setup.handle_key(key(KeyCode::Left));
        }
        assert!(!setup.electric_in_use());
        setup.pot_reader = |_, _| Err("no network in this test".into());
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        // Its profile keeps the shares, and reopens with them.
        let choices = setup.profile_choices();
        assert_eq!(choices.split, ["PHOTON=80"]);
        assert_eq!(
            choices.token_label().as_deref(),
            Some("Hash split PHOTON 80%")
        );
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_choices(&choices);
        assert!(reopened.split && !reopened.electric);
        assert_eq!(reopened.shares(), setup.shares());
        assert_eq!(reopened.token_selected, reopened.split_index());
        // And with nothing at all, Start says so.
        setup.open_settings(SettingsRow::Share(0));
        setup.handle_key(key(KeyCode::Enter));
        for _ in 0..16 {
            setup.handle_key(key(KeyCode::Left));
        }
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert!(setup.status_line.contains("at least one token"));
        std::fs::remove_dir_all(dir).unwrap();
    }

    // Your own P2Pool node: "Your templates" on, your node,
    // and a server that runs P2Pool and mines at it.
    #[test]
    fn an_asic_can_mine_at_its_own_p2pool_node() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.asic_mining = AsicMining::JoinPool;
        setup.pool_kind = PoolKind::P2PoolV2;
        setup.config.payout_address = chipnet_payout(4);
        setup.open_settings(SettingsRow::JobDeclaration);
        assert!(setup_text(&setup).contains("join a P2Pool node, which builds the jobs"));
        setup.handle_key(key(KeyCode::Right));
        assert!(setup.own_p2pool);
        assert!(setup_text(&setup).contains("Pickaxe runs your own P2Pool v2 node"));
        let rows = setup.settings_rows();
        assert!(rows.contains(&SettingsRow::Node));
        assert!(!rows.contains(&SettingsRow::PoolAddress) && !rows.contains(&SettingsRow::PoolKey));
        // Your own P2Pool node needs your BCH node.
        setup.config.node_url = None;
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert_eq!(setup.step, SetupStep::Connections);
        assert!(setup.status_line.contains("your own BCH node"));
        setup.config.node_url = Some("http://user:pass@127.0.0.1:48332".into());
        // With block notices off, P2Pool hears of blocks
        // on the node's P2P port (`a_p2pool_without_block_notices_...`).
        setup.node_zmq = "off".into();
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(setup.node_p2p().as_deref(), Some("127.0.0.1:48333"));
        setup.node_zmq.clear();
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(setup.server_setup(), Some(ServerSetup::OwnP2Pool));
        match asic_serve_command(&ServerSetup::OwnP2Pool, &setup.server_options()) {
            Some(crate::cli::StratumV2Command::Serve {
                own_p2pool,
                upstream,
                upstream_user,
                tp_listen,
                fallback_pool,
                job_declaration,
                start_difficulty,
                sv1_listen,
                ..
            }) => {
                assert!(own_p2pool);
                assert!(upstream.is_empty() && upstream_user.is_none());
                assert!(tp_listen.is_none() && fallback_pool.is_empty());
                assert!(job_declaration.is_none() && start_difficulty.is_none());
                assert!(sv1_listen.is_some());
            }
            other => panic!("{other:?}"),
        }
        // Joining someone's P2Pool node mines there under your share address.
        let identity = "bchtest:q…,p2p=tp2pool:…".to_string();
        match asic_serve_command(
            &ServerSetup::JoinP2Pool {
                address: "p2pool.example:3361".into(),
                key: "KEY".into(),
                identity: identity.clone(),
            },
            &setup.server_options(),
        ) {
            Some(crate::cli::StratumV2Command::Serve {
                own_p2pool,
                upstream,
                upstream_user,
                job_declaration,
                ..
            }) => {
                assert!(!own_p2pool && job_declaration.is_none());
                assert_eq!(upstream, ["stratum2+tcp://p2pool.example:3361/KEY"]);
                assert_eq!(upstream_user, Some(identity));
            }
            other => panic!("{other:?}"),
        }
        // The profile saves as joining a pool, with P2Pool kept beside it,
        // and reopens as your own P2Pool node.
        let saved = setup.saved_server().unwrap();
        assert_eq!(saved.mode, crate::config::SavedMode::AsicJoin);
        assert_eq!(saved.join, None);
        let choices = setup.profile_choices();
        assert!(choices.p2pool && choices.own_p2pool);
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        reopened.apply_choices(&choices);
        assert_eq!(reopened.pool_kind, PoolKind::P2PoolV2);
        assert!(reopened.own_p2pool);
        assert_eq!(reopened.server_setup(), Some(ServerSetup::OwnP2Pool));
    }

    /// A public upstream supplies jobs without a local node;
    /// building BCH jobs ourselves must never mistake Fulcrum for a node.
    #[test]
    fn mining_source_requirement_matrix_separates_token_pool_and_own_template_jobs() {
        use crate::config::SavedDeclaration as Declaration;
        #[derive(Clone, Copy, Debug)]
        enum Scenario {
            Photon,
            GpuPool,
            SoloBch,
            PublicPool,
            PublicPoolJd(Declaration),
            PublicP2Pool,
            PublicP2PoolJd,
            OwnP2Pool,
            RunBchPool,
        }
        let cases = [
            (Scenario::Photon, false),
            (Scenario::GpuPool, false),
            (Scenario::SoloBch, true),
            (Scenario::PublicPool, false),
            (Scenario::PublicPoolJd(Declaration::Full), true),
            (Scenario::PublicPoolJd(Declaration::Coinbase), true),
            (Scenario::PublicPoolJd(Declaration::FullRequired), true),
            (Scenario::PublicPoolJd(Declaration::CoinbaseRequired), true),
            (Scenario::PublicP2Pool, false),
            (Scenario::PublicP2PoolJd, true),
            (Scenario::OwnP2Pool, true),
            (Scenario::RunBchPool, true),
        ];
        for network in [MiningNetwork::Mainnet, MiningNetwork::Chipnet] {
            for (scenario, needs_node) in cases {
                for with_node in [false, true] {
                    let mode = match scenario {
                        Scenario::Photon => MiningMode::Gpu,
                        Scenario::GpuPool | Scenario::RunBchPool => MiningMode::Pool,
                        _ => MiningMode::Asic,
                    };
                    let mut setup = setup_for(mode);
                    setup.config.set_network(network);
                    setup.config.payout_address =
                        crate::config::reprefix_p2pkh_payout(&chipnet_payout(4), network).unwrap();
                    setup.config.fulcrum_url = Some("wss://fulcrum.invalid:50004".into());
                    setup.config.node_url = with_node.then(|| "http://node.invalid:8332".into());
                    setup.pool_target = if matches!(scenario, Scenario::GpuPool) {
                        1
                    } else {
                        0
                    };
                    setup.asic_mining = if matches!(
                        scenario,
                        Scenario::PublicPool
                            | Scenario::PublicPoolJd(_)
                            | Scenario::PublicP2Pool
                            | Scenario::PublicP2PoolJd
                            | Scenario::OwnP2Pool
                    ) {
                        AsicMining::JoinPool
                    } else {
                        AsicMining::Solo
                    };
                    setup.pool_kind = if matches!(
                        scenario,
                        Scenario::PublicP2Pool | Scenario::PublicP2PoolJd | Scenario::OwnP2Pool
                    ) {
                        PoolKind::P2PoolV2
                    } else {
                        PoolKind::Normal
                    };
                    setup.own_p2pool = matches!(scenario, Scenario::OwnP2Pool);
                    setup.job_declaration = match scenario {
                        Scenario::PublicPoolJd(mode) => Some(mode),
                        Scenario::PublicP2PoolJd => Some(Declaration::FullRequired),
                        _ => None,
                    };
                    setup.join_address = "pool.invalid:3336".into();
                    setup.join_key = "KEY".into();
                    setup.p2pool_prepare_api = "https://pool.invalid/jd_prepare".into();
                    setup.open_settings(SettingsRow::Start);
                    let action = setup.handle_key(key(KeyCode::Enter));
                    let missing = needs_node && !with_node;
                    assert_eq!(
                        action,
                        if missing {
                            SetupAction::Continue
                        } else {
                            SetupAction::Complete
                        },
                        "{scenario:?} {network:?} node={with_node}: {}",
                        setup.status_line
                    );
                    if missing {
                        assert_eq!(setup.step, SetupStep::Connections, "{scenario:?}");
                        assert_eq!(setup.connection_kind, ConnectionKind::Node);
                        if matches!(scenario, Scenario::PublicP2PoolJd) {
                            assert!(setup.status_line.contains("public P2Pool"));
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn leaving_public_pool_mode_cannot_bypass_bch_node_setup() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.config.payout_address = chipnet_payout(4);
        setup.config.node_url = None;
        setup.asic_mining = AsicMining::JoinPool;
        setup.join_address = "pool.invalid:3336".into();
        setup.join_key = "KEY".into();
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        setup.open_settings(SettingsRow::Mining);
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.asic_mining, AsicMining::Solo);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert_eq!(setup.connection_kind, ConnectionKind::Node);
        assert_eq!(setup.step, SetupStep::Connections);
    }

    #[test]
    fn public_p2pool_own_templates_keep_the_node_and_helper_in_the_profile() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.asic_mining = AsicMining::JoinPool;
        setup.pool_kind = PoolKind::P2PoolV2;
        setup.config.payout_address = chipnet_payout(4);
        setup.join_address = "pool.example:3336".into();
        setup.join_key = "KEY".into();
        setup.open_settings(SettingsRow::JobDeclaration);
        setup.handle_key(key(KeyCode::Right));
        setup.handle_key(key(KeyCode::Right));
        assert!(!setup.own_p2pool);
        assert_eq!(
            setup.job_declaration,
            Some(crate::config::SavedDeclaration::FullRequired)
        );
        assert!(setup.settings_rows().contains(&SettingsRow::Node));
        assert!(setup.settings_rows().contains(&SettingsRow::P2PoolApi));
        setup.config.node_url = Some("http://user:pass@127.0.0.1:48332".into());
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert_eq!(setup.current_row(), SettingsRow::P2PoolApi);
        setup.p2pool_prepare_api = "https://pool.example/jd_prepare".into();
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        let saved = setup.saved_server().unwrap();
        assert!(saved.validate(setup.config.network).is_ok());
        let choices = setup.profile_choices();
        let mut reopened = setup_for(MiningMode::Asic);
        reopened.apply_saved_server(Some(&saved));
        reopened.apply_choices(&choices);
        assert_eq!(reopened.p2pool_prepare_api, setup.p2pool_prepare_api);
        assert_eq!(reopened.job_declaration, setup.job_declaration);
        match asic_serve_command(
            &reopened.server_setup().unwrap(),
            &reopened.server_options(),
        )
        .unwrap()
        {
            crate::cli::StratumV2Command::Serve {
                job_declaration,
                p2pool_prepare_api,
                own_p2pool,
                ..
            } => {
                assert!(!own_p2pool);
                assert_eq!(
                    job_declaration,
                    Some(crate::cli::JobDeclarationMode::FullRequired)
                );
                assert_eq!(p2pool_prepare_api, saved.p2pool_prepare_api);
            }
            _ => panic!("wrong command"),
        }
    }

    // What: a joined P2Pool node's API typed in the setup is checked, kept in
    // the profile and given to the server; a normal pool, your own P2Pool
    // node and a cleared row give none, and the server looks for it itself.
    // Look here if: the P2Pool API row, SavedServer or asic_serve_command
    // changes.
    #[test]
    fn a_joined_p2pool_nodes_api_is_kept_and_given_to_the_server() {
        let started_with = |setup: &SetupFlow| match asic_serve_command(
            &setup.server_setup().unwrap(),
            &setup.server_options(),
        )
        .unwrap()
        {
            crate::cli::StratumV2Command::Serve { p2pool_api, .. } => p2pool_api,
            _ => panic!("wrong command"),
        };
        // Typed as the row's editor hands it over.
        let typed = |setup: &mut SetupFlow, value: &str| {
            setup.begin_edit(TextField::P2PoolScreens, value.to_owned());
            setup.commit_text(TextField::P2PoolScreens)
        };
        let mut setup = setup_for(MiningMode::Asic);
        setup.asic_mining = AsicMining::JoinPool;
        setup.pool_kind = PoolKind::P2PoolV2;
        setup.config.payout_address = chipnet_payout(4);
        setup.join_address = "pool.example:3336".into();
        setup.join_key = "KEY".into();
        assert_eq!(started_with(&setup), None);
        setup.advanced_open = true;
        assert!(setup.settings_rows().contains(&SettingsRow::P2PoolScreens));
        for wrong in ["pool.example:5000", "http://user:secret@pool.example"] {
            assert!(typed(&mut setup, wrong).is_err());
        }
        typed(&mut setup, "http://pool.example:5000/").unwrap();
        let api = Some("http://pool.example:5000".to_owned());
        assert_eq!(started_with(&setup), api);
        let saved = setup.saved_server().unwrap();
        assert_eq!(saved.p2pool_api, api);
        saved.validate(MiningNetwork::Chipnet).unwrap();
        let mut reopened = setup_for(MiningMode::Asic);
        reopened.config.payout_address = chipnet_payout(4);
        reopened.apply_saved_server(Some(&saved));
        reopened.apply_choices(&setup.profile_choices());
        assert_eq!(started_with(&reopened), api);
        // Left typed, but not this pool's.
        setup.pool_kind = PoolKind::Normal;
        assert_eq!(started_with(&setup), None);
        assert_eq!(setup.saved_server().unwrap().p2pool_api, None);
        setup.pool_kind = PoolKind::P2PoolV2;
        setup.own_p2pool = true;
        assert_eq!(started_with(&setup), None);
        assert_eq!(setup.saved_server().unwrap().p2pool_api, None);
        setup.own_p2pool = false;
        typed(&mut setup, "").unwrap();
        assert_eq!(started_with(&setup), None);
        // A profile edited by hand is checked too.
        let mut wrong = saved.clone();
        wrong.p2pool_api = Some("pool.example".into());
        assert!(wrong.validate(MiningNetwork::Chipnet).is_err());
        let mut solo = saved;
        solo.join = None;
        assert!(solo.validate(MiningNetwork::Chipnet).is_err());
    }

    // The choices kept beside the profiles, by profile name.
    #[test]
    fn profile_choices_are_kept_renamed_and_dropped_with_their_profile() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-profile-choices-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let profiles = dir.join("config.profiles.json");
        assert!(ProfileChoices::load(&profiles).is_empty());
        let own = ProfileChoices {
            p2pool: true,
            own_p2pool: true,
            ..ProfileChoices::default()
        };
        ProfileChoices::save(&profiles, "Antminer", &own).unwrap();
        ProfileChoices::save(
            &profiles,
            "Rig",
            &ProfileChoices {
                split: vec!["PHOTON=80".into(), "ELECTRIC=20".into()],
                ..ProfileChoices::default()
            },
        )
        .unwrap();
        // The defaults keep no entry.
        ProfileChoices::save(&profiles, "Plain", &ProfileChoices::default()).unwrap();
        let all = ProfileChoices::load(&profiles);
        assert_eq!(all.len(), 2);
        assert_eq!(all["Antminer"], own);
        ProfileChoices::rename(&profiles, "Antminer", Some("S21")).unwrap();
        ProfileChoices::rename(&profiles, "Rig", None).unwrap();
        let all = ProfileChoices::load(&profiles);
        assert_eq!(all.keys().collect::<Vec<_>>(), ["S21"]);
        assert_eq!(all["S21"], own);
        // A file from a newer build with more choices still opens.
        std::fs::write(
            ProfileChoices::path(&profiles),
            r#"{"S21":{"p2pool":true,"own_p2pool":false,"later":1}}"#,
        )
        .unwrap();
        assert!(ProfileChoices::load(&profiles)["S21"].p2pool);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn token_mode_does_not_require_a_node() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.asic_tokens = two_asic_tokens;
        setup.template_port = Some(48442);
        setup.fallback_pools = vec!["stratum2+tcp://a.example:3336/KEY".into()];
        setup.asic_target = 1;
        setup.config.node_url = None;
        setup.config.payout_address = "bchtest:not-an-address".into();
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.current_row(), SettingsRow::Address);
        assert!(
            setup.status_line.contains("the token's wins go to it"),
            "{}",
            setup.status_line
        );
        setup.config.payout_address = chipnet_payout(3);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(setup.server_setup(), Some(ServerSetup::Solo));
        match asic_serve_command(&ServerSetup::Solo, &setup.server_options()) {
            Some(crate::cli::StratumV2Command::Serve {
                asic_token,
                tp_listen,
                fallback_pool,
                upstream,
                public,
                ..
            }) => {
                assert_eq!(asic_token.as_deref(), Some("Pickaxe ASIC test token"));
                assert_eq!(tp_listen, None);
                assert!(fallback_pool.is_empty() && upstream.is_empty() && !public);
            }
            other => panic!("not an ASIC server: {other:?}"),
        }
        let saved = setup.saved_server().unwrap();
        assert_eq!(saved.asic_token.as_deref(), Some("Pickaxe ASIC test token"));
        assert_eq!((saved.tp_port, saved.fallback_pools.len()), (None, 0));
        SavedConfig {
            network: Some("chipnet".into()),
            server: Some(saved.clone()),
            ..SavedConfig::default()
        }
        .validate()
        .unwrap();
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.asic_tokens = two_asic_tokens;
        reopened.apply_saved_server(Some(&saved));
        assert_eq!((reopened.mode, reopened.asic_target), (MiningMode::Asic, 1));
        assert_eq!(
            reopened.server_options().asic_token.as_deref(),
            Some("Pickaxe ASIC test token")
        );
        // The same profile after the token is gone: Start says none is
        // deployed.
        let mut gone = setup_for(MiningMode::Gpu);
        gone.apply_saved_server(Some(&saved));
        assert_eq!(gone.asic_target, 1);
        gone.open_settings(SettingsRow::Start);
        gone.handle_key(key(KeyCode::Enter));
        assert!(gone
            .status_line
            .contains("No ASIC-exclusive token is deployed"));
    }

    /// The rows of the Advanced section, in order.
    fn advanced_rows(setup: &mut SetupFlow) -> Vec<SettingsRow> {
        setup.advanced_open = true;
        let rows = setup.settings_rows();
        let start = rows
            .iter()
            .position(|row| *row == SettingsRow::Advanced)
            .unwrap()
            + 1;
        let end = rows
            .iter()
            .position(|row| *row == SettingsRow::ProfileName)
            .unwrap();
        // Every mode's section ends with the app's own updates row
        // (`every_advanced_section_ends_with_pickaxe_updates`).
        assert_eq!(rows[end - 1], SettingsRow::AutoUpdate);
        rows[start..end - 1].to_vec()
    }

    // Pickaxe's own updates
    // What: the notice takes no line of its own: it sits on the right of the
    // header's top border, and the heading stays as it was.
    // Look here if: with_update_notice changes.
    #[test]
    fn the_update_notice_sits_on_the_headers_top_border() {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 3)).unwrap();
        let notice = crate::update::State::Ready {
            version: crate::update::release::Version(0, 0, 5),
            signed: true,
            waiting: None,
        }
        .notice();
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new("PICKAXE MINER   Profiles")
                        .block(notice_on_border(Block::bordered(), notice)),
                    frame.area(),
                )
            })
            .unwrap();
        fn row(terminal: &Terminal<ratatui::backend::TestBackend>, y: u16) -> String {
            (0..80)
                .map(|x| terminal.backend().buffer()[(x, y)].symbol().to_owned())
                .collect()
        }
        assert!(
            row(&terminal, 0).ends_with(" Updated to v0.0.5 · restart to apply ┐"),
            "{}",
            row(&terminal, 0)
        );
        assert!(
            row(&terminal, 1).starts_with("│PICKAXE MINER   Profiles"),
            "{}",
            row(&terminal, 1)
        );
        // Without news the border is plain.
        terminal
            .draw(|frame| {
                frame.render_widget(
                    Paragraph::new("x").block(notice_on_border(Block::bordered(), None)),
                    frame.area(),
                )
            })
            .unwrap();
        assert!(row(&terminal, 0)
            .chars()
            .skip(1)
            .take(78)
            .all(|ch| ch == '─'));
    }

    // Pickaxe's own updates
    // What: the last row of every mode's Advanced section steps through on,
    // notify and off; it is saved for the app (updates/settings.json), not
    // the profile, and says what the mode does in this build.
    // Look here if: with_advanced or the AutoUpdate row changes.
    #[test]
    fn every_advanced_section_ends_with_pickaxe_updates() {
        for mode in [MiningMode::Gpu, MiningMode::Asic, MiningMode::Pool] {
            let mut setup = setup_for(mode);
            assert!(!setup.settings_rows().contains(&SettingsRow::AutoUpdate));
            advanced_rows(&mut setup);
        }
        let mut setup = setup_for(MiningMode::Gpu);
        setup.advanced_open = true;
        setup.open_settings(SettingsRow::AutoUpdate);
        let (label, value, hint) = settings_line(&setup, SettingsRow::AutoUpdate);
        assert_eq!((label, hint), ("Pickaxe updates", "< >"));
        assert_eq!(value.text, crate::update::Settings::default().describe());
        assert!(
            value.text.starts_with(if crate::update::trust::has_key() {
                "on:"
            } else {
                "notify"
            }),
            "{}",
            value.text
        );
        assert_eq!(
            settings_kind(&setup, SettingsRow::AutoUpdate),
            ItemKind::Cycle { enter: None }
        );
        // Outside a run (no updates folder) a change is refused, not lost
        // silently.
        setup.handle_key(key(KeyCode::Right));
        assert!(
            setup.status_line.contains("not set up"),
            "{}",
            setup.status_line
        );
    }

    // What: the GPU modes' Advanced rows: GPU alone (a farm coordinator) the
    // rigs' port, rigs only (once the port is on) and the token donation; a
    // rig its backup coordinators and name; a GPU pool its fee address, port
    // and donation.
    // Look here if: settings_rows' GPU arms change.
    #[test]
    fn gpu_fold_rows_follow_the_mode() {
        let mut alone = setup_for(MiningMode::Gpu);
        assert_eq!(
            advanced_rows(&mut alone),
            [SettingsRow::RigPort, SettingsRow::TokenDonation]
        );
        alone.rig_port = Some(3340);
        assert_eq!(
            advanced_rows(&mut alone),
            [
                SettingsRow::RigPort,
                SettingsRow::RigsOnly,
                SettingsRow::TokenDonation
            ]
        );
        let mut rig = setup_for(MiningMode::Gpu);
        rig.gpu_join = true;
        assert_eq!(
            advanced_rows(&mut rig),
            [SettingsRow::Backups, SettingsRow::RigName]
        );
        let mut pool = setup_for(MiningMode::Pool);
        pool.pool_target = 1;
        assert_eq!(
            advanced_rows(&mut pool),
            [
                SettingsRow::FeeAddress,
                SettingsRow::RigPort,
                SettingsRow::TokenDonation
            ]
        );
    }

    // What: Left/Right turns a farm's rigs on (3340) and off, and the rigs
    // only row follows; Enter types another port (0 refused); a GPU pool's
    // port changes but never turns off.
    // Look here if: the RigPort or RigsOnly rows change.
    #[test]
    fn rig_port_toggles_and_rigs_only_appears_only_with_it() {
        let mut setup = setup_for(MiningMode::Gpu);
        setup.open_settings(SettingsRow::RigPort);
        assert!(setup_text(&setup).contains("off; only this PC mines"));
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.rig_port, Some(3340));
        assert!(setup.settings_rows().contains(&SettingsRow::RigsOnly));
        assert!(setup_text(&setup).contains("on, port 3340: your rigs join this PC"));
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input.clear();
        type_text(&mut setup, "0");
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup.status_line.contains("1 to 65535"),
            "{}",
            setup.status_line
        );
        setup.handle_key(key(KeyCode::Esc));
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input.clear();
        type_text(&mut setup, "3350");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.rig_port, Some(3350));
        setup.open_settings(SettingsRow::RigsOnly);
        assert!(setup_text(&setup).contains("mines with its GPUs too"));
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.rigs_only);
        assert!(setup_text(&setup).contains("only the rigs mine"));
        assert_eq!(
            gpu_launch(None, &setup.server_options()),
            Some(GpuLaunch::Rigs {
                port: 3350,
                public: None,
                rigs_only: true
            })
        );
        setup.open_settings(SettingsRow::RigPort);
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.rig_port, None);
        assert!(!setup.settings_rows().contains(&SettingsRow::RigsOnly));
        assert!(!setup.server_options().rigs_only);
        assert_eq!(
            gpu_launch(None, &setup.server_options()),
            Some(GpuLaunch::Alone)
        );
        // A GPU pool always takes rigs.
        let mut pool = setup_for(MiningMode::Pool);
        pool.pool_target = 1;
        pool.open_settings(SettingsRow::RigPort);
        assert!(setup_text(&pool).contains("3340: other people's rigs join the pool here"));
        pool.handle_key(key(KeyCode::Right));
        assert_eq!(pool.rig_port, None);
        assert!(pool.status_line.contains("always takes rigs"));
    }

    // What: a rig's name takes up to 64 printable characters; empty is the
    // computer's name; the backups of a rig are coordinators, each with its
    // key, and start in order after the main coordinator.
    // Look here if: the RigName or rig Backups rows, or gpu_launch, change.
    #[test]
    fn rig_name_and_backup_coordinators_are_checked() {
        let mut setup = setup_for(MiningMode::Gpu);
        setup.gpu_join = true;
        setup.join_address = "192.0.2.1:3340".into();
        setup.join_key = "KEY".into();
        setup.open_settings(SettingsRow::RigName);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, &"r".repeat(65));
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup.status_line.contains("64 printable"),
            "{}",
            setup.status_line
        );
        setup.handle_key(key(KeyCode::Esc));
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "rack-7");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.rig_name, "rack-7");
        setup.open_settings(SettingsRow::Backups);
        assert!(setup_text(&setup).contains("no backup coordinators"));
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "192.0.2.2:3340");
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup
                .status_line
                .contains("give each backup coordinator as"),
            "{}",
            setup.status_line
        );
        setup.handle_key(key(KeyCode::Esc));
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "stratum2+tcp://192.0.2.2:3340/KEY2");
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup_text(&setup).contains("1 backup coordinators"));
        assert_eq!(
            gpu_launch(setup.server_setup().as_ref(), &setup.server_options()),
            Some(GpuLaunch::Rig {
                coordinators: vec![
                    ("192.0.2.1:3340".into(), "KEY".into()),
                    ("192.0.2.2:3340".into(), "KEY2".into())
                ],
                name: Some("rack-7".into())
            })
        );
    }

    // What: GPU profiles keep their values: a farm (its port and rigs only),
    // a rig (backup coordinators and its name), a GPU pool (a port other
    // than 3340); a plain GPU profile saves no server; each reopens as it
    // was, and the profile list names a farm.
    // Look here if: saved_server or apply_saved_server's GPU parts change.
    #[test]
    fn gpu_profiles_keep_farm_rig_and_pool_values() {
        let valid = |saved: &SavedServer| {
            SavedConfig {
                network: Some("chipnet".into()),
                server: Some(saved.clone()),
                ..SavedConfig::default()
            }
            .validate()
            .unwrap();
        };
        let mut farm = setup_for(MiningMode::Gpu);
        assert_eq!(farm.saved_server(), None);
        farm.rig_port = Some(3350);
        farm.rigs_only = true;
        let saved = farm.saved_server().unwrap();
        assert_eq!(saved.mode, SavedMode::GpuFarm);
        assert_eq!((saved.rig_port, saved.rigs_only), (Some(3350), true));
        valid(&saved);
        let mut reopened = setup_for(MiningMode::Asic);
        reopened.apply_saved_server(Some(&saved));
        assert_eq!(reopened.mode, MiningMode::Gpu);
        assert_eq!((reopened.rig_port, reopened.rigs_only), (Some(3350), true));
        let summary = profile_summary(
            &SavedConfig {
                server: Some(saved),
                ..SavedConfig::default()
            },
            MiningNetwork::Chipnet,
            "CUDA:0",
            None,
        );
        assert_eq!(summary, "GPU farm · Chipnet · PHOTON · rigs :3350");
        let mut rig = setup_for(MiningMode::Gpu);
        rig.gpu_join = true;
        rig.join_address = "192.0.2.1:3340".into();
        rig.join_key = "KEY".into();
        rig.rig_name = "rack-7".into();
        rig.backups = vec!["stratum2+tcp://192.0.2.2:3340/KEY2".into()];
        let saved = rig.saved_server().unwrap();
        assert_eq!(saved.rig_name.as_deref(), Some("rack-7"));
        assert_eq!(saved.backups.len(), 1);
        valid(&saved);
        let mut reopened = setup_for(MiningMode::Gpu);
        reopened.apply_saved_server(Some(&saved));
        assert_eq!(reopened.server_options(), rig.server_options());
        let mut pool = setup_for(MiningMode::Pool);
        pool.pool_target = 1;
        assert_eq!(pool.saved_server().unwrap().rig_port, None);
        pool.rig_port = Some(3341);
        let saved = pool.saved_server().unwrap();
        assert_eq!(saved.rig_port, Some(3341));
        valid(&saved);
        assert_eq!(
            gpu_launch(pool.server_setup().as_ref(), &pool.server_options()),
            Some(GpuLaunch::Rigs {
                port: 3341,
                public: Some((pool.pool_fee, None)),
                rigs_only: true
            })
        );
    }

    // What: in the GPU modes the donation row is the GPU token's, from its
    // default in 0.5% steps, down to 0% (2026-10-24) and no lower.
    // Look here if: token_donation_terms changes.
    #[test]
    fn gpu_donation_row_steps_from_its_default_down_to_zero() {
        let mut setup = setup_for(MiningMode::Gpu);
        setup.open_settings(SettingsRow::TokenDonation);
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup_text(&setup).contains("4.00% of PHOTON mining work (default 4.00%)"),
            "{}",
            setup_text(&setup)
        );
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(
            setup.config.token_donation(),
            crate::donation::TokenDonation::from_bps(450)
        );
        for _ in 0..10 {
            setup.handle_key(key(KeyCode::Left));
        }
        assert_eq!(setup.config.token_donation().bps(), 400);
        assert!(
            setup_text(&setup).contains("4.00% of PHOTON mining work (default 4.00%)"),
            "{}",
            setup_text(&setup)
        );
    }

    #[test]
    fn an_asic_pool_can_name_its_blocks() {
        let mut setup = setup_for(MiningMode::Pool);
        // The pool's name is in the Advanced section, which
        // opens by itself when a row inside it is chosen.
        assert!(!setup.settings_rows().contains(&SettingsRow::PoolName));
        setup.open_settings(SettingsRow::PoolName);
        assert!(setup.advanced_open);
        assert!(setup.settings_rows().contains(&SettingsRow::PoolName));
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, &"x".repeat(21));
        setup.handle_key(key(KeyCode::Enter));
        // A longer name is cut to fit, never refused.
        assert_eq!(setup.pool_tag, "x".repeat(20));
        assert!(
            setup.status_line.contains("is cut to"),
            "{}",
            setup.status_line
        );
        // The field opens with the name it keeps.
        setup.open_settings(SettingsRow::PoolName);
        setup.handle_key(key(KeyCode::Enter));
        for _ in 0..20 {
            setup.handle_key(key(KeyCode::Backspace));
        }
        type_text(&mut setup, "/MyPool/");
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup_text(&setup).contains("/MyPool/"));
        let Some(ServerSetup::Public { tag, .. }) = setup.server_setup() else {
            panic!("an ASIC pool setup")
        };
        assert_eq!(tag.as_deref(), Some("/MyPool/"));
        // A GPU pool's claims have no coinbase of their own to name.
        setup.pool_target = 1;
        assert!(!setup.settings_rows().contains(&SettingsRow::PoolName));
    }

    #[test]
    fn only_p2pool_v2_is_coming_soon_and_bch_asic_mining_is_offered() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.step = SetupStep::Token;
        let screen = setup_text(&setup);
        assert!(screen.contains("BCH + merge-mined CashTokens"), "{screen}");
        assert!(!screen.contains("coming soon"), "{screen}");
        // None registered yet, said per network.
        assert!(
            screen.contains("None is deployed on Chipnet yet."),
            "{screen}"
        );
        setup.open_settings(SettingsRow::AsicTarget);
        assert!(!setup_text(&setup).contains("coming soon"));
    }

    #[test]
    fn profiles_keep_the_mode_and_pool_values() {
        use crate::donation::bch::FeeMode;
        let mut pool = setup_for(MiningMode::Pool);
        pool.config.payout_address = chipnet_payout(3);
        pool.pool_fee = "1.5".parse().unwrap();
        pool.pool_fee_mode = FeeMode::Work;
        pool.pool_tag = "/MyPool/".into();
        let pool = pool.saved_server().expect("a pool saves its mode");
        let mut rig = setup_for(MiningMode::Gpu);
        rig.gpu_join = true;
        rig.join_address = "192.0.2.7:3340".into();
        rig.join_key = "KEY".into();
        let rig = rig.saved_server().expect("a rig saves its coordinator");
        let mut join = setup_for(MiningMode::Asic);
        join.asic_mining = AsicMining::JoinPool;
        join.join_address = "stratum2+tcp://pool.example:3336/KEY".into();
        let join = join.saved_server().expect("joining saves the pool");
        assert_eq!(setup_for(MiningMode::Gpu).saved_server(), None);
        assert_eq!(
            setup_for(MiningMode::Asic).saved_server().map(|s| s.mode),
            Some(SavedMode::AsicSolo)
        );

        let mut reopened = setup_for(MiningMode::Gpu);
        for (name, server) in [("Pool", &pool), ("Rig", &rig), ("Join", &join)] {
            let settings = SavedConfig {
                network: Some("chipnet".into()),
                address: Some(chipnet_payout(3)),
                server: Some(server.clone()),
                ..SavedConfig::default()
            };
            settings.validate().unwrap();
            reopened
                .profiles
                .profiles
                .push(crate::config::MiningProfile {
                    name: name.into(),
                    settings,
                });
        }
        reopened.open_profile(0).unwrap();
        assert_eq!((reopened.mode, reopened.pool_target), (MiningMode::Pool, 0));
        assert_eq!(reopened.pool_fee.to_string(), "1.50%");
        assert_eq!(reopened.pool_fee_mode, FeeMode::Work);
        assert_eq!(reopened.pool_tag, "/MyPool/");
        assert_eq!(reopened.saved_server().as_ref(), Some(&pool));
        assert!(setup_text(&reopened).contains("Start the Public Solo Endpoint"));
        reopened.open_profile(1).unwrap();
        assert_eq!((reopened.mode, reopened.gpu_join), (MiningMode::Gpu, true));
        assert_eq!(reopened.join_address, "192.0.2.7:3340");
        assert_eq!(
            reopened.pool_tag, "",
            "one profile's values never carry over"
        );
        reopened.open_profile(2).unwrap();
        assert_eq!(
            (reopened.mode, reopened.asic_mining),
            (MiningMode::Asic, AsicMining::JoinPool)
        );
        assert_eq!(reopened.join_key, "");
        assert_eq!(reopened.saved_server().as_ref(), Some(&join));
        // The list names each mode and never shows a pool address or key.
        reopened.step = SetupStep::Profiles;
        let list = setup_text(&reopened);
        for expected in [
            "Public Solo Endpoint",
            "fee 1.50%",
            "GPU rig",
            "ASIC at a pool",
        ] {
            assert!(list.contains(expected), "{expected}: {list}");
        }
        for hidden in ["pool.example", "192.0.2.7", "KEY", "/MyPool/"] {
            assert!(!list.contains(hidden), "{hidden}: {list}");
        }
        // A new profile starts as plain GPU mining.
        reopened.new_profile().unwrap();
        assert_eq!(
            (
                reopened.mode,
                reopened.gpu_join,
                reopened.join_address.as_str()
            ),
            (MiningMode::Gpu, false, "")
        );
    }

    #[test]
    fn running_a_pool_sets_its_fee_and_starts_a_public_pool() {
        use crate::donation::bch::FeeMode;
        let mut setup = setup_for(MiningMode::Pool);
        setup.step = SetupStep::Token;
        let screen = setup_text(&setup);
        // Named by hardware, each with its modes.
        assert!(screen.contains("ASIC"), "{screen}");
        assert!(screen.contains("GPU rigs"));
        assert!(screen.contains("Public Solo Endpoint, Non-custodial Pool or P2Pool v2"));
        assert!(screen.contains("Public Solo Endpoint for GPU rigs"));
        assert!(!screen.contains("ASIC pool") && !screen.contains("GPU pool"));
        assert!(!screen.contains("coming soon"));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.current_row(), SettingsRow::PoolMode);
        // The fee: 0.5% steps, and where it comes from.
        setup.open_settings(SettingsRow::PoolFee);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.pool_fee.to_string(), "1.50%");
        setup.open_settings(SettingsRow::FeeFrom);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.pool_fee_mode, FeeMode::Work);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.pool_fee_mode, FeeMode::Both);
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.pool_fee_mode, FeeMode::Work);
        // The fee address must be a q or p address on this network.
        setup.open_settings(SettingsRow::FeeAddress);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "not-an-address");
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.status_line.contains("q or p"));
        setup.handle_key(key(KeyCode::Esc));
        let screen = setup_text(&setup);
        assert!(screen.contains("1.50% after the donation"), "{screen}");
        assert!(screen.contains("Mining work"));
        assert!(screen.contains("Start the Public Solo Endpoint"));
        // A GPU pool starts with the token's sources (no node
        // of its own), its fee is mining time, and it pays q addresses.
        setup.config.payout_address = chipnet_payout(3);
        setup.pool_target = 1;
        assert!(!setup.settings_rows().contains(&SettingsRow::FeeFrom));
        assert!(setup.settings_rows().contains(&SettingsRow::Fulcrum));
        let screen = setup_text(&setup);
        assert!(screen.contains("of each rig's mining time"), "{screen}");
        setup.pool_fee_address = crate::tx::cashaddr_with_version(
            1 << 3,
            &[0x33; 20],
            crate::config::MiningNetwork::Chipnet,
        );
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert!(
            setup.status_line.contains("must be a q address"),
            "{}",
            setup.status_line
        );
        setup.pool_fee_address.clear();
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.server_setup(),
            Some(ServerSetup::GpuPool {
                fee: "1.5".parse().unwrap(),
                address: None,
            })
        );
        // A GPU pool has one mode, so no mode row.
        assert!(!setup.settings_rows().contains(&SettingsRow::PoolMode));
        assert!(setup_text(&setup).contains("Start the Public Solo Endpoint for GPU rigs"));
        setup.pool_target = 0;
        // A Public Solo Endpoint builds blocks from the operator's own node.
        setup.config.node_url = None;
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Connections);
        setup.config.node_url = Some("http://user:pass@127.0.0.1:48332".into());
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.server_setup(),
            Some(ServerSetup::Public {
                fee: "1.5".parse().unwrap(),
                mode: FeeMode::Work,
                address: None,
                tag: None,
            })
        );
    }

    // What: Run a pool → ASIC pool runs a Public Solo Endpoint, a
    // Non-custodial Pool or P2Pool v2, each with its rows, a line saying
    // what differs, the server it starts and the profile it saves; your own
    // P2Pool v2 node under Join a pool keeps its behaviour under the new
    // names; a P2Pool with block notices off needs the node's P2P address.
    // Look here if: `PoolMode`, `p2pool_settings` or a P2Pool row change.

    /// The setup screen, tall enough for every row of the Advanced section.
    fn tall_text(setup: &SetupFlow) -> String {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(180, 64)).unwrap();
        terminal.draw(|frame| render_setup(frame, setup)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    /// A folder of its own for one test's profiles.
    fn pool_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-pool-modes-{name}-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// An ASIC pool in `mode` on Chipnet, paid to a P2PKH address, with a
    /// saved node, saving its profile in `dir`.
    fn pool_in(mode: PoolMode, dir: &Path) -> SetupFlow {
        let mut setup = setup_for(MiningMode::Pool);
        setup.profile_path = Some(dir.join("config.profiles.json"));
        setup.pool_mode = mode;
        setup.config.payout_address = chipnet_payout(5);
        setup
            .sources
            .put(
                MiningNetwork::Chipnet,
                ConnectionKind::Node,
                None,
                "http://192.168.1.20:48332",
            )
            .unwrap();
        setup.apply_connections().unwrap();
        setup.open_settings(SettingsRow::PoolMode);
        setup
    }

    fn start(setup: &mut SetupFlow) -> SetupAction {
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter))
    }

    #[test]
    fn run_a_pool_offers_three_modes_with_their_rows_and_hints() {
        use SettingsRow::*;
        let mut setup = setup_for(MiningMode::Pool);
        setup.step = SetupStep::Token;
        assert!(setup_text(&setup).contains("Non-custodial"));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.current_row(), PoolMode);
        setup.advanced_open = true;
        let every = [
            PoolFee, FeeAddress, PoolName, Sv1Port, Sv2Port, Donation, Node, NodeZmq,
        ];
        let solo_endpoint = [FeeFrom, StartDifficulty, Templates, AcceptJd];
        let p2pool = [P2PoolDonation, FallbackPools];
        for (mode, hint, linked) in [
            (
                super::PoolMode::PublicSolo,
                "each miner keeps their own blocks",
                false,
            ),
            (
                super::PoolMode::NonCustodial,
                "P2Pool on your server alone",
                false,
            ),
            (
                super::PoolMode::P2PoolV2,
                "linked with other P2Pool servers",
                true,
            ),
        ] {
            assert_eq!(setup.pool_mode, mode);
            let rows = setup.settings_rows();
            let text = tall_text(&setup);
            assert!(text.contains(mode.name()) && text.contains(hint), "{text}");
            assert!(!text.contains("coming soon"), "{text}");
            assert!(text.contains(mode.start()), "{text}");
            assert_eq!(
                settings_line(&setup, PoolMode).1.text,
                mode.name(),
                "the row reads the owner's name"
            );
            for row in every {
                assert!(rows.contains(&row), "{mode:?} {row:?}");
            }
            for row in solo_endpoint {
                assert_eq!(rows.contains(&row), !mode.p2pool(), "{mode:?} {row:?}");
            }
            for row in p2pool {
                assert_eq!(rows.contains(&row), mode.p2pool(), "{mode:?} {row:?}");
            }
            assert_eq!(rows.contains(&Peers), linked, "{mode:?}");
            if mode.p2pool() {
                // Two donations, never confused, and P2Pool's limits.
                // The Pickaxe donation shows its rate only once opened.
                assert!(!text.contains("mined for Pickaxe"), "{text}");
                for words in [
                    "Pickaxe donation",
                    "P2Pool donation",
                    "1.00% of each block, to the P2Pool project (P2Pool's own; default 1%)",
                    "in its coinbase",
                    "at most 10%",
                    "P2Pool cuts it to fit its tag",
                ] {
                    assert!(text.contains(words), "{mode:?} {words}: {text}");
                }
            } else {
                assert!(!text.contains("P2Pool donation"), "{text}");
            }
            if linked && p2pool_seed_count(MiningNetwork::Chipnet) == 0 {
                assert!(text.contains("none of yours · no seeds yet"), "{text}");
            }
            setup.open_settings(PoolMode);
            setup.handle_key(key(KeyCode::Right));
        }
        assert_eq!(setup.pool_mode, super::PoolMode::PublicSolo, "round again");
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.pool_mode, super::PoolMode::P2PoolV2);
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.status_line.contains("Left/Right"));
    }

    #[test]
    fn each_pool_mode_starts_its_server_with_its_flags() {
        use crate::donation::bch::FeeMode;
        let fallback = "stratum2+tcp://fallback.example:3336/KEY".to_owned();
        for mode in super::PoolMode::ALL {
            let dir = pool_dir("start");
            let mut setup = pool_in(mode, &dir);
            setup.pool_fee = "2".parse().unwrap();
            setup.pool_fee_mode = FeeMode::Work;
            setup.pool_tag = "/MyPool/".into();
            setup.accept_jd = Some(crate::config::SavedAccept::Both);
            setup.fallback_pools = vec![fallback.clone()];
            setup.config.p2pool.donation = Some("0.5".parse().unwrap());
            assert_eq!(start(&mut setup), SetupAction::Complete, "{mode:?}");
            let result = setup.finish().unwrap();
            let server = result.server.clone().unwrap();
            let expected = match mode {
                super::PoolMode::PublicSolo => ServerSetup::Public {
                    fee: "2".parse().unwrap(),
                    mode: FeeMode::Work,
                    address: None,
                    tag: Some("/MyPool/".into()),
                },
                _ => ServerSetup::P2PoolPool {
                    fee: "2".parse().unwrap(),
                    address: None,
                    tag: Some("/MyPool/".into()),
                    standalone: mode == super::PoolMode::NonCustodial,
                },
            };
            assert_eq!(server, expected);
            let Some(crate::cli::StratumV2Command::Serve {
                public,
                own_p2pool,
                pool_fee,
                pool_fee_mode,
                pool_tag,
                fallback_pool,
                accept_job_declaration,
                tp_listen,
                start_difficulty,
                upstream,
                ..
            }) = asic_serve_command(&server, &result.options)
            else {
                panic!("{mode:?} starts no server")
            };
            assert!(public && upstream.is_empty(), "{mode:?}");
            assert_eq!(own_p2pool, mode.p2pool(), "--own-p2pool for {mode:?}");
            assert_eq!(pool_fee, Some("2".parse().unwrap()));
            assert_eq!(pool_tag.as_deref(), Some("/MyPool/"));
            if mode.p2pool() {
                // P2Pool pays the fee in the coinbase, builds the jobs and
                // sets the difficulty; its fallback pools go with it.
                assert_eq!(pool_fee_mode, Some(FeeMode::Coinbase));
                assert_eq!(fallback_pool, std::slice::from_ref(&fallback));
                assert!(accept_job_declaration.is_none() && tp_listen.is_none());
                assert!(start_difficulty.is_none());
                assert_eq!(
                    result.config.p2pool,
                    crate::config::SavedP2Pool {
                        donation: Some("0.5".parse().unwrap()),
                        standalone: mode == super::PoolMode::NonCustodial,
                        node_p2p: None,
                    },
                    "--p2pool-standalone and --p2pool-donation for {mode:?}"
                );
            } else {
                assert_eq!(pool_fee_mode, Some(FeeMode::Work));
                assert!(fallback_pool.is_empty());
                assert!(accept_job_declaration.is_some());
                assert!(!result.config.p2pool.standalone);
            }
            // The window starts the same server (`gui::launch`): the
            // same command from the same result.
            assert!(gpu_launch(result.server.as_ref(), &result.options).is_none());
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    #[test]
    fn pool_mode_profiles_save_and_reopen_every_field() {
        let dir = pool_dir("profiles");
        let path = dir.join("config.profiles.json");
        let fee_address = chipnet_payout(6);
        let peer = "/ip4/203.0.113.7/tcp/6884".to_owned();
        for (name, mode) in [
            ("Alone", super::PoolMode::NonCustodial),
            ("Linked", super::PoolMode::P2PoolV2),
            ("Endpoint", super::PoolMode::PublicSolo),
        ] {
            let mut setup = pool_in(mode, &dir);
            setup.profiles = MiningProfiles::load_optional(&path).unwrap();
            setup.pool_fee = "2.5".parse().unwrap();
            setup.pool_fee_address = fee_address.clone();
            setup.pool_tag = "/MyPool/".into();
            setup.sv1_port = 4333;
            setup.sv2_port = 4336;
            setup.node_zmq = "off".into();
            setup.config.p2pool.node_p2p = Some("192.168.1.20:48333".into());
            setup.config.bch_donation = "2".parse().unwrap();
            setup.config.p2pool.donation = Some("0.5".parse().unwrap());
            setup.fallback_pools = vec!["stratum2+tcp://fallback.example:3336/KEY".into()];
            setup.p2pool_peers = vec![peer.clone()];
            setup.profile_name_input = name.into();
            assert_eq!(start(&mut setup), SetupAction::Complete, "{name}");
            setup.finish().unwrap();
        }
        let saved = MiningProfiles::load_optional(&path).unwrap();
        assert_eq!(saved.profiles.len(), 3);
        for (index, mode) in [
            super::PoolMode::NonCustodial,
            super::PoolMode::P2PoolV2,
            super::PoolMode::PublicSolo,
        ]
        .into_iter()
        .enumerate()
        {
            let mut reopened = pool_in(super::PoolMode::PublicSolo, &dir);
            reopened.mode = MiningMode::Gpu;
            reopened.profiles = saved.clone();
            reopened.p2pool_peers = load_p2pool_peers(&path);
            reopened.open_profile(index).unwrap();
            assert_eq!(
                (reopened.mode, reopened.pool_target, reopened.pool_mode),
                (MiningMode::Pool, 0, mode)
            );
            assert_eq!(reopened.pool_fee.to_string(), "2.50%");
            assert_eq!(reopened.pool_fee_address, fee_address);
            assert_eq!(reopened.pool_tag, "/MyPool/");
            assert_eq!((reopened.sv1_port, reopened.sv2_port), (4333, 4336));
            assert_eq!(reopened.node_zmq, "off");
            assert_eq!(reopened.config.bch_donation.to_string(), "2.00%");
            if mode.p2pool() {
                assert_eq!(
                    reopened.config.p2pool.donation,
                    Some("0.5".parse().unwrap())
                );
                assert_eq!(
                    reopened.config.p2pool.node_p2p.as_deref(),
                    Some("192.168.1.20:48333")
                );
                assert_eq!(reopened.fallback_pools.len(), 1);
                assert!(tall_text(&reopened).contains(mode.name()));
            } else {
                // A Public Solo Endpoint keeps no P2Pool settings.
                assert!(saved.profiles[index].settings.p2pool.is_none());
                assert!(reopened.fallback_pools.is_empty());
            }
            // The list names each mode.
            reopened.step = SetupStep::Profiles;
            assert!(setup_text(&reopened).contains(mode.name()));
        }
        // Your peers, in P2Pool's own settings (`pickaxe p2pool peers`).
        #[cfg(feature = "stratum-v2")]
        assert_eq!(
            crate::p2pool::Settings::load(&dir.join("p2pool"))
                .unwrap()
                .peers,
            std::slice::from_ref(&peer)
        );
        // Your own P2Pool v2 node under Join a pool saves and reopens too.
        let mut own = pool_in(super::PoolMode::PublicSolo, &dir);
        own.profiles = saved;
        own.mode = MiningMode::Asic;
        own.asic_mining = AsicMining::JoinPool;
        own.pool_kind = PoolKind::P2PoolV2;
        own.own_p2pool = true;
        own.config.p2pool.donation = Some("2".parse().unwrap());
        own.fallback_pools = vec!["stratum2+tcp://fallback.example:3336/KEY".into()];
        own.profile_name_input = "Own".into();
        assert_eq!(start(&mut own), SetupAction::Complete);
        let result = own.finish().unwrap();
        assert_eq!(result.server, Some(ServerSetup::OwnP2Pool));
        assert!(!result.config.p2pool.standalone);
        let saved = MiningProfiles::load_optional(&path).unwrap();
        let mut reopened = pool_in(super::PoolMode::PublicSolo, &dir);
        reopened.profiles = saved;
        reopened.open_profile(3).unwrap();
        assert_eq!(reopened.server_setup(), Some(ServerSetup::OwnP2Pool));
        assert_eq!(reopened.config.p2pool.donation, Some("2".parse().unwrap()));
        assert_eq!(reopened.fallback_pools.len(), 1);
        reopened.step = SetupStep::Profiles;
        assert!(setup_text(&reopened).contains("ASIC at your P2Pool v2"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_p2pool_without_block_notices_needs_the_nodes_p2p_address() {
        let dir = pool_dir("knuth");
        for mode in [super::PoolMode::NonCustodial, super::PoolMode::P2PoolV2] {
            let mut setup = pool_in(mode, &dir);
            setup.advanced_open = true;
            assert!(!setup.settings_rows().contains(&SettingsRow::NodeP2p));
            setup.open_settings(SettingsRow::NodeZmq);
            setup.handle_key(key(KeyCode::Right));
            assert!(setup.notices_off());
            // Off: the P2P address row, with the node's host by default.
            assert!(setup.settings_rows().contains(&SettingsRow::NodeP2p));
            let text = tall_text(&setup);
            assert!(
                text.contains("192.168.1.20:48333 (your node's host; default)"),
                "{text}"
            );
            assert!(text.contains("P2Pool hears of new blocks on your node's P2P port"));
            assert_eq!(start(&mut setup), SetupAction::Complete, "{mode:?}");
            assert_eq!(setup.p2pool_settings().unwrap().node_p2p, None);
            // One typed in is checked, then started with.
            setup.open_settings(SettingsRow::NodeP2p);
            setup.handle_key(key(KeyCode::Enter));
            type_text(&mut setup, "node.lan");
            setup.handle_key(key(KeyCode::Enter));
            assert!(
                setup.status_line.contains("HOST:PORT"),
                "{}",
                setup.status_line
            );
            setup.handle_key(key(KeyCode::Esc));
            setup.open_settings(SettingsRow::NodeP2p);
            setup.handle_key(key(KeyCode::Enter));
            type_text(&mut setup, "10.0.0.5:48333");
            setup.handle_key(key(KeyCode::Enter));
            assert_eq!(start(&mut setup), SetupAction::Complete);
            assert_eq!(
                setup.p2pool_settings().unwrap().node_p2p.as_deref(),
                Some("10.0.0.5:48333")
            );
            // A node whose host Pickaxe cannot read gives no address.
            setup.config.p2pool.node_p2p = None;
            setup.config.node_url = Some("http://[fd7a::5".into());
            assert_eq!(start(&mut setup), SetupAction::Continue);
            assert_eq!(setup.current_row(), SettingsRow::NodeP2p);
            assert!(
                setup.status_line.contains("P2P port"),
                "{}",
                setup.status_line
            );
            assert!(tall_text(&setup).contains("unknown; enter your node's P2P address"));
            // With notices on, the address is neither asked for nor kept.
            setup.config.p2pool.node_p2p = Some("10.0.0.5:48333".into());
            setup.node_zmq.clear();
            assert!(!setup.settings_rows().contains(&SettingsRow::NodeP2p));
            assert_eq!(start(&mut setup), SetupAction::Complete);
            assert_eq!(setup.p2pool_settings().unwrap().node_p2p, None);
        }
        // Your own P2Pool v2 node under Join a pool: the same.
        let mut own = pool_in(super::PoolMode::PublicSolo, &dir);
        own.mode = MiningMode::Asic;
        own.asic_mining = AsicMining::JoinPool;
        own.pool_kind = PoolKind::P2PoolV2;
        own.own_p2pool = true;
        own.node_zmq = "off".into();
        own.advanced_open = true;
        assert!(own.settings_rows().contains(&SettingsRow::NodeP2p));
        assert_eq!(start(&mut own), SetupAction::Complete);
        own.config.node_url = Some("http://[fd7a::5".into());
        assert_eq!(start(&mut own), SetupAction::Continue);
        assert_eq!(own.current_row(), SettingsRow::NodeP2p);
        // A Public Solo Endpoint asks its node for new blocks itself.
        let mut endpoint = pool_in(super::PoolMode::PublicSolo, &dir);
        endpoint.node_zmq = "off".into();
        endpoint.advanced_open = true;
        assert!(!endpoint.settings_rows().contains(&SettingsRow::NodeP2p));
        endpoint.config.node_url = Some("http://[fd7a::5".into());
        assert_eq!(start(&mut endpoint), SetupAction::Complete);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn p2pool_modes_keep_p2pools_limits() {
        let dir = pool_dir("limits");
        let mut setup = pool_in(super::PoolMode::NonCustodial, &dir);
        // The fee: at most 10%, from the coinbase; no fee source row.
        setup.pool_fee = "10".parse().unwrap();
        setup.open_settings(SettingsRow::PoolFee);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.pool_fee.to_string(), "10.00%");
        assert!(setup.status_line.contains("at most 10%"));
        assert!(!setup.settings_rows().contains(&SettingsRow::FeeFrom));
        // P2Pool's own donation: 0% to 10% in 0.5% steps, 1% by default.
        assert_eq!(setup.p2pool_donation().to_string(), "1.00%");
        setup.open_settings(SettingsRow::P2PoolDonation);
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.p2pool_donation().to_string(), "0.50%");
        for _ in 0..3 {
            setup.handle_key(key(KeyCode::Left));
        }
        assert_eq!(setup.config.p2pool.donation, Some("0".parse().unwrap()));
        for _ in 0..30 {
            setup.handle_key(key(KeyCode::Right));
        }
        assert_eq!(setup.p2pool_donation().to_string(), "10.00%");
        assert!(setup.status_line.contains("at most 10%"));
        // Back at 1%, nothing is kept: P2Pool's default.
        for _ in 0..18 {
            setup.handle_key(key(KeyCode::Left));
        }
        assert_eq!(setup.config.p2pool.donation, None);
        // The pool name is the pool signature of P2Pool, kept as typed: P2Pool
        // fits it, so no name is refused.
        setup.open_settings(SettingsRow::PoolName);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "/A Pool Name Longer Than 24/");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.pool_tag, "/A Pool Name Longer Than 24/");
        assert!(setup.status_line.is_empty(), "{}", setup.status_line);
        // A fee or a name a Public Solo Endpoint takes is refused at Start.
        setup.pool_mode = super::PoolMode::PublicSolo;
        setup.pool_fee = "12".parse().unwrap();
        setup.pool_tag = "/EighteenBytes!!/".into();
        assert_eq!(start(&mut setup), SetupAction::Complete);
        setup.pool_mode = super::PoolMode::P2PoolV2;
        assert_eq!(start(&mut setup), SetupAction::Continue);
        assert_eq!(setup.current_row(), SettingsRow::PoolFee);
        assert!(setup.status_line.contains("at most 10%"));
        setup.pool_fee = "10".parse().unwrap();
        // A long pool name no longer stops Start.
        setup.pool_tag = "/EighteenBytes!!/".into();
        start(&mut setup);
        assert_ne!(setup.current_row(), SettingsRow::PoolName);
        assert!(
            !setup.status_line.contains("pool name") && !setup.status_line.contains("signature"),
            "{}",
            setup.status_line
        );
        setup.pool_tag = "/MyPool/".into();
        // Peers: P2P addresses P2Pool dials, each once.
        setup.open_settings(SettingsRow::Peers);
        setup.handle_key(key(KeyCode::Enter));
        type_text(&mut setup, "203.0.113.7:6884");
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.status_line.contains("/ip4/"), "{}", setup.status_line);
        setup.handle_key(key(KeyCode::Esc));
        #[cfg(feature = "stratum-v2")]
        {
            setup.open_settings(SettingsRow::Peers);
            setup.handle_key(key(KeyCode::Enter));
            type_text(
                &mut setup,
                "/ip4/203.0.113.7/tcp/6884 /dns4/pool.example.com/tcp/6884,/ip4/203.0.113.7/tcp/6884",
            );
            setup.handle_key(key(KeyCode::Enter));
            assert_eq!(
                setup.p2pool_peers,
                [
                    "/ip4/203.0.113.7/tcp/6884",
                    "/dns4/pool.example.com/tcp/6884"
                ]
            );
            assert!(tall_text(&setup).contains("2 of yours"));
        }
        assert_eq!(start(&mut setup), SetupAction::Complete);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_p2pool_says_it_needs_bchn_when_the_node_is_not() {
        let dir = pool_dir("bchn");
        let mut setup = pool_in(super::PoolMode::NonCustodial, &dir);
        let node = |client: &str| crate::node::NodeCheck::Ready {
            info: crate::node::NodeInfo {
                client: client.into(),
                chain: "chip".into(),
                blocks: 300_000,
                headers: 300_000,
                syncing: false,
                progress: 1.0,
            },
            follows_photon: false,
        };
        let url = setup
            .sources
            .list(MiningNetwork::Chipnet, ConnectionKind::Node)[0]
            .clone();
        let note = "P2Pool itself needs Bitcoin Cash Node for now: its startup check refuses Knuth";
        setup.node_checks.insert(url.clone(), node("Knuth 0.70.0"));
        assert!(tall_text(&setup).contains(note));
        setup.pool_mode = super::PoolMode::PublicSolo;
        assert!(
            !tall_text(&setup).contains(note),
            "a Public Solo Endpoint mines on Knuth"
        );
        setup.pool_mode = super::PoolMode::P2PoolV2;
        setup
            .node_checks
            .insert(url, node("Bitcoin Cash Node 29.1.0"));
        assert!(!tall_text(&setup).contains("needs Bitcoin Cash Node"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn asic_mining_reads_solo_or_join_a_pool() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.open_settings(SettingsRow::Mining);
        assert_eq!(settings_line(&setup, SettingsRow::Mining).1.text, "Solo");
        assert!(setup_text(&setup).contains("your blocks pay you"));
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(
            settings_line(&setup, SettingsRow::Mining).1.text,
            "Join a pool"
        );
        assert!(setup_text(&setup).contains("mining at someone else's server"));
        // Your node's templates at P2Pool: your own P2Pool v2 node.
        setup.pool_kind = PoolKind::P2PoolV2;
        setup.own_p2pool = true;
        let text = tall_text(&setup);
        assert!(
            text.contains("your own P2Pool v2 node, linked with other P2Pool servers"),
            "{text}"
        );
        assert!(text.contains("Pickaxe runs your own P2Pool v2 node with it"));
        assert!(setup.settings_rows().contains(&SettingsRow::Peers));
        // The GPU modes keep their own words.
        let gpu = setup_for(MiningMode::Gpu);
        assert!(settings_line(&gpu, SettingsRow::Mining)
            .1
            .text
            .starts_with("Solo (claims"));
    }

    #[cfg(feature = "stratum-v2")]
    #[test]
    fn the_setups_p2pool_limits_are_p2pools() {
        assert_eq!(
            P2POOL_DONATION_DEFAULT_BPS,
            crate::p2pool::launch::DEFAULT_DONATION_BPS
        );
        assert_eq!(P2POOL_MAX_BPS, crate::p2pool::launch::MAX_CUT_BPS);
    }

    #[test]
    /// Checks that a new setup reaches Settings in three choices.
    fn new_setup_walks_hardware_network_token_to_settings() {
        let devices = test_devices();
        let default_device = devices[0].clone();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices,
            BackendKind::Auto,
            std::slice::from_ref(&default_device),
        )
        .unwrap();
        assert_eq!(setup.selected, 0);
        assert_eq!(setup.step, SetupStep::Hardware);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Network);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Token);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Settings);
        assert_eq!(setup.current_row(), SettingsRow::Gpu);
        assert_eq!(setup.config.token, crate::config::MiningToken::Photon);
        setup.handle_key(key(KeyCode::Esc));
        assert_eq!(setup.step, SetupStep::Token);
    }

    #[test]
    /// Checks that Start needs a valid address and then completes setup.
    fn settings_start_requires_a_valid_address() {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert_eq!(setup.current_row(), SettingsRow::Address);
        assert!(setup.status_line.contains("payout address"));

        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.editing, Some(TextField::Address));
        type_text(&mut setup, "x");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.editing, Some(TextField::Address));
        assert!(!setup.status_line.is_empty());

        setup.text_input = crate::config::DONATION_ADDRESS.into();
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.editing, None);
        assert_eq!(setup.config.payout_address, crate::config::DONATION_ADDRESS);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
    }

    #[test]
    /// Checks that Left/Right change the GPU and intensity rows within range.
    fn settings_rows_change_gpu_and_intensity_in_place() {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        setup.open_settings(SettingsRow::Gpu);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.selected, 1);
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.selected, 0);

        setup.open_settings(SettingsRow::Intensity);
        for _ in 0..20 {
            setup.handle_key(key(KeyCode::Left));
        }
        assert_eq!(setup.config.intensity, 10);
        for _ in 0..20 {
            setup.handle_key(key(KeyCode::Right));
        }
        assert_eq!(setup.config.intensity, 100);
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.status_line.contains("Left/Right"));
    }

    /// Two discrete GPUs and an integrated one, as setup lists them.
    fn rig_devices() -> Vec<GpuDevice> {
        let mut devices = test_devices();
        devices.push(GpuDevice {
            index: 1,
            name: "Radeon iGPU".into(),
            vendor: "AMD".into(),
            vram_bytes: None,
            backend: BackendKind::Wgpu,
            detail: String::new(),
            integrated: true,
            ready: true,
            pci: None,
        });
        devices
    }

    // Test: choosing several GPUs in setup ####
    #[test]
    fn gpu_list_ticks_several_gpus_and_saves_the_choice() {
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            rig_devices(),
            BackendKind::Auto,
            &[],
        )
        .unwrap();
        // Every discrete GPU mines by default, and that saves as the default.
        assert_eq!(setup.chosen, [true, true, false]);
        assert_eq!(setup.saved_choice(), DeviceSelection::Default);
        setup.open_settings(SettingsRow::Gpu);
        assert!(setup_text(&setup).contains("2 GPUs: Primary CUDA, Secondary HIP"));
        setup.handle_key(key(KeyCode::Right));
        assert!(setup.status_line.contains("press Enter"));

        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Gpus);
        assert!(setup_text(&setup).contains("[ ] Radeon iGPU"));
        setup.handle_key(key(KeyCode::Down));
        setup.handle_key(key(KeyCode::Down));
        setup.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(setup.saved_choice(), DeviceSelection::WithIntegrated);
        setup.handle_key(key(KeyCode::Up));
        setup.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(setup.saved_choice(), DeviceSelection::Indices(vec![0, 2]));
        setup.handle_key(key(KeyCode::Up));
        setup.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(setup.chosen, [false, false, true]);
        // The last ticked GPU stays ticked.
        setup.handle_key(key(KeyCode::Up));
        setup.handle_key(key(KeyCode::Char(' ')));
        assert_eq!(setup.chosen, [false, false, true]);
        assert!(setup.status_line.contains("At least one GPU"));

        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Settings);
        assert_eq!(setup.current_row(), SettingsRow::Gpu);
        assert_eq!(setup.chosen_gpus()[0].name, "Radeon iGPU");
        // With one GPU ticked, Left/Right moves the choice.
        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.chosen, [true, false, false]);

        let mut named = SetupFlow::new(
            RuntimeConfig::default(),
            rig_devices(),
            BackendKind::Cuda,
            &rig_devices()[..1],
        )
        .unwrap();
        named.chosen = vec![true, true, true];
        assert_eq!(named.saved_choice(), DeviceSelection::WithIntegrated);
        named.chosen = vec![false, true, true];
        // With a named backend, a saved choice keeps the backend's ordinals.
        assert_eq!(named.saved_choice(), DeviceSelection::Indices(vec![0, 1]));
    }

    #[test]
    fn profiles_restore_their_gpu_choice_and_the_command_line_wins() {
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            rig_devices(),
            BackendKind::Auto,
            &[],
        )
        .unwrap();
        let mut payout = RuntimeConfig::default();
        payout
            .set_payout("bitcoincash:zphqsyxwagf5z2mnl66p2e4r6tgvu48pqys3lr2frh".into())
            .unwrap();
        let profile = |backend: &str, devices: DeviceSelection| {
            SavedConfig::from_effective(backend, &devices, &payout)
        };
        for (name, settings) in [
            ("Old", profile("cuda", DeviceSelection::Indices(vec![0]))),
            (
                "Pair",
                profile("auto", DeviceSelection::Indices(vec![0, 2])),
            ),
            ("Every", profile("auto", DeviceSelection::WithIntegrated)),
        ] {
            setup.profiles.upsert(None, name, settings).unwrap();
        }
        let label = |setup: &SetupFlow, name: &str| {
            let profile = setup
                .profiles
                .profiles
                .iter()
                .find(|profile| profile.name == name)
                .unwrap();
            setup.profile_gpus(&profile.settings)
        };
        assert_eq!(label(&setup, "Old"), "Primary CUDA");
        assert_eq!(label(&setup, "Pair"), "2 GPUs");
        assert_eq!(label(&setup, "Every"), "3 GPUs");

        let position = |setup: &SetupFlow, name: &str| {
            setup
                .profiles
                .profiles
                .iter()
                .position(|profile| profile.name == name)
                .unwrap()
        };
        let old = position(&setup, "Old");
        setup.open_profile(old).unwrap();
        assert_eq!(setup.chosen, [true, false, false]);
        let pair = position(&setup, "Pair");
        setup.open_profile(pair).unwrap();
        assert_eq!(setup.chosen, [true, false, true]);
        let every = position(&setup, "Every");
        setup.open_profile(every).unwrap();
        assert_eq!(setup.chosen, [true, true, true]);

        setup.overrides.gpus = Some(vec![(BackendKind::Hip, 0)]);
        setup.open_profile(pair).unwrap();
        assert_eq!(setup.chosen, [false, true, false]);
    }

    // A saved profile can change its token: its Settings page
    // starts with a Token row whose Enter opens the token list on the
    // profile's own token; Esc there, or a choice, comes back to the same
    // profile's settings. The GPU Mining row names solo mining "Solo".
    #[test]
    fn a_saved_profile_changes_its_token_from_its_settings() {
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            test_devices(),
            BackendKind::Auto,
            &[],
        )
        .unwrap();
        let mut payout = RuntimeConfig::default();
        payout
            .set_payout("bitcoincash:zphqsyxwagf5z2mnl66p2e4r6tgvu48pqys3lr2frh".into())
            .unwrap();
        let settings =
            SavedConfig::from_effective("auto", &DeviceSelection::Indices(vec![0]), &payout);
        setup.profiles.upsert(None, "Usual", settings).unwrap();
        setup.open_profile(0).unwrap();
        assert_eq!(setup.active_profile, Some(0));
        assert_eq!(setup.settings_rows()[0], SettingsRow::Token);
        let screen = setup_text(&setup);
        assert!(
            screen.contains("Token") && screen.contains("PHOTON"),
            "{screen}"
        );
        assert!(screen.contains("Solo (claims to your address)"), "{screen}");
        assert!(!screen.contains("Alone"), "{screen}");

        setup.open_settings(SettingsRow::Token);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Token);
        let photon = setup
            .matching_tokens()
            .iter()
            .position(|token| *token == setup.config.token)
            .unwrap();
        assert_eq!(setup.token_selected, photon);
        setup.handle_key(key(KeyCode::Esc));
        assert_eq!(setup.step, SetupStep::Settings);
        assert_eq!(setup.current_row(), SettingsRow::Token);
        assert_eq!(setup.active_profile, Some(0));

        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Settings);
        assert_eq!(setup.active_profile, Some(0));
    }

    #[test]
    fn setup_rejects_unknown_token_and_accepts_chipnet_photon() {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Enter));
        setup.token_input = "wrong-token".into();
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Token);
        assert!(setup.status_line.contains("unknown token"));
        setup.handle_key(key(KeyCode::Esc));
        setup.handle_key(key(KeyCode::Down));
        assert_eq!(setup.config.network, MiningNetwork::Chipnet);
        setup.handle_key(key(KeyCode::Enter));
        setup.token_input = crate::protocol::MAINNET_CATEGORY_HEX.into();
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Token);
        assert!(setup.status_line.contains("unknown token"));
        setup.token_input = "PHOTON".into();
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Settings);
        assert!(setup.status_line.is_empty());
        assert_eq!(setup.config.network, MiningNetwork::Chipnet);
        assert_eq!(setup.config.token, crate::config::MiningToken::Photon);
    }

    #[test]
    fn asic_path_starts_bch_mining_once_payout_and_node_are_set() {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        setup.handle_key(key(KeyCode::Down));
        assert_eq!(setup.mode, MiningMode::Asic);
        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Token);
        let token_screen = setup_text(&setup);
        assert!(token_screen.contains("BCH + merge-mined CashTokens"));
        assert!(token_screen.contains("ASIC-exclusive CashTokens"));
        setup.handle_key(key(KeyCode::Down));
        assert_eq!(setup.asic_target, 1);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Settings);
        let rows = setup.settings_rows();
        assert!(!rows.contains(&SettingsRow::Gpu));
        assert!(!rows.contains(&SettingsRow::Intensity));
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        // No ASIC-exclusive token is registered yet.
        assert!(
            setup
                .status_line
                .contains("No ASIC-exclusive token is deployed"),
            "{}",
            setup.status_line
        );
        // BCH: a payout address, then the miner's own node, are required.
        setup.asic_target = 0;
        assert!(setup_text(&setup).contains("Start the BCH ASIC server"));
        setup.config.payout_address.clear();
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.status_line.contains("payout address"));
        let public_key = secp256k1::PublicKey::from_secret_key(
            &secp256k1::SecretKey::from_secret_bytes([2; 32]).unwrap(),
        )
        .serialize();
        setup.config.payout_address = crate::config::reprefix_p2pkh_payout(
            &crate::reward::p2pkh_cashaddr_from_public_key(&public_key).unwrap(),
            setup.config.network,
        )
        .unwrap();
        setup.config.node_url = None;
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert!(setup.status_line.contains("own BCH node"));
        // Straight to the BCH node list, which looks for a node on this PC.
        assert_eq!(setup.step, SetupStep::Connections);
        assert_eq!(setup.connection_kind, ConnectionKind::Node);
        assert!(!matches!(setup.local_node, LocalNodeCheck::Idle));
        setup.config.node_url = Some("http://user:pass@127.0.0.1:8332".into());
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
    }

    // What: the BCH node list shows what the search found on this computer
    // besides BCHN on its default port (a node on another port, a Fulcrum
    // server, ZMQ), and the Fulcrum list the Fulcrum servers it found.
    // Look here if: find_here_start, found_here or their lines change.
    #[test]
    fn found_items_on_this_pc_are_shown() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.find_here = |network| {
            use crate::node_find::{Found, FulcrumReport};
            vec![
                Found::Node {
                    url: crate::node::local_node_url(network).into(),
                    who: "Bitcoin Cash Node",
                    check: crate::node::NodeCheck::NeedsLogin,
                },
                Found::Node {
                    url: "http://127.0.0.1:8332".into(),
                    who: "Knuth (its default on every network)",
                    check: crate::node::NodeCheck::NoAnswer("timed out".into()),
                },
                Found::Fulcrum {
                    url: "ws://127.0.0.1:64003".into(),
                    report: Ok(FulcrumReport {
                        server: "Fulcrum 1.12.0".into(),
                        height: 320_000,
                    }),
                },
                Found::Zmq {
                    url: "tcp://127.0.0.1:28332".into(),
                },
            ]
        };
        setup.connection_kind = ConnectionKind::Node;
        setup.step = SetupStep::Connections;
        setup.check_local_node();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while setup.found.is_none() && std::time::Instant::now() < deadline {
            setup.poll_local_node();
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(setup.found_here().len(), 3);
        let screen = setup_text(&setup);
        assert!(screen.contains("On this PC: Knuth"), "{screen}");
        assert!(
            screen.contains("Fulcrum 1.12.0 at ws://127.0.0.1:64003"),
            "{screen}"
        );
        assert!(
            screen.contains("ZMQ block notices at tcp://127.0.0.1:28332"),
            "{screen}"
        );
        setup.connection_kind = ConnectionKind::Fulcrum;
        let screen = setup_text(&setup);
        assert!(
            screen.contains("Add from this PC: Fulcrum 1.12.0 at ws://127.0.0.1:64003"),
            "{screen}"
        );
        assert!(!screen.contains("ZMQ"), "{screen}");
    }

    // What: F searches a computer by name; a public address waits for [Y];
    // what answers there is listed, and Enter adds the node found, which
    // the list then checks.
    // Look here if: find_there_start, found_offers or add_found change.
    #[test]
    fn another_computer_is_searched_and_its_node_added() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.find_there = |host, _, public_ok| {
            use crate::node_find::{Found, NotSearched};
            match (host, public_ok) {
                ("203.0.113.9", false) => Err(NotSearched::NeedsYes(
                    "203.0.113.9 is on the internet, not this computer or your network; try it anyway?"
                        .into(),
                )),
                ("203.0.113.9", true) => Ok(Vec::new()),
                _ => Ok(vec![
                    Found::Node {
                        url: format!("http://{host}:48332"),
                        who: "Bitcoin Cash Node",
                        check: crate::node::NodeCheck::NeedsLogin,
                    },
                    Found::Zmq {
                        url: format!("tcp://{host}:28332"),
                    },
                ]),
            }
        };
        setup.connection_kind = ConnectionKind::Node;
        setup.step = SetupStep::Connections;
        let wait = |setup: &mut SetupFlow| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while setup.finder_there.is_some() && std::time::Instant::now() < deadline {
                setup.poll_local_node();
                thread::sleep(Duration::from_millis(10));
            }
        };
        setup.handle_key(key(KeyCode::Char('f')));
        assert_eq!(setup.editing, Some(TextField::Computer));
        type_text(&mut setup, "203.0.113.9");
        assert!(
            setup_text(&setup).contains("Computer (name, .local name or address): 203.0.113.9_")
        );
        setup.handle_key(key(KeyCode::Enter));
        wait(&mut setup);
        assert!(
            setup.status_line.ends_with("try it anyway? [Y] yes"),
            "{}",
            setup.status_line
        );
        setup.handle_key(key(KeyCode::Char('y')));
        wait(&mut setup);
        let screen = setup_text(&setup);
        assert!(
            screen.contains("Nothing answers on 203.0.113.9 at the usual ports."),
            "{screen}"
        );
        setup.handle_key(key(KeyCode::Char('F')));
        type_text(&mut setup, "cypherpunkdeb.local");
        setup.handle_key(key(KeyCode::Enter));
        wait(&mut setup);
        let screen = setup_text(&setup);
        assert!(
            screen.contains("Add from cypherpunkdeb.local: Bitcoin Cash Node at http://cypherpunkdeb.local:48332"),
            "{screen}"
        );
        assert!(
            screen.contains(
                "On cypherpunkdeb.local: ZMQ block notices at tcp://cypherpunkdeb.local:28332"
            ),
            "{screen}"
        );
        // The cursor rested on "+ add", so it moved to the node found.
        assert_eq!(setup.connection_selected, 1);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(
            setup
                .sources
                .list(MiningNetwork::Chipnet, ConnectionKind::Node),
            ["http://cypherpunkdeb.local:48332"]
        );
        assert!(setup.found_offers().is_empty());
        assert!(setup.node_checks_rx.is_some());
    }

    // What: T lists the Tailscale network's computers; Enter searches the
    // one chosen and goes back to the list; Tailscale's errors are shown.
    // Look here if: open_tailscale or handle_tailscale_key change.
    #[test]
    fn tailscale_computers_are_listed_and_searched() {
        let mut setup = setup_for(MiningMode::Asic);
        setup.list_tailscale = || {
            Ok(vec![
                crate::node_find::TailscalePeer {
                    name: "cypherpunkdeb".into(),
                    address: "100.101.102.103".into(),
                },
                crate::node_find::TailscalePeer {
                    name: "laptop".into(),
                    address: "100.101.102.104".into(),
                },
            ])
        };
        setup.connection_kind = ConnectionKind::Fulcrum;
        setup.step = SetupStep::Connections;
        setup.handle_key(key(KeyCode::Char('t')));
        assert_eq!(setup.step, SetupStep::TailscalePeers);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while setup.tailscale.is_none() && std::time::Instant::now() < deadline {
            setup.poll_local_node();
            thread::sleep(Duration::from_millis(10));
        }
        let screen = setup_text(&setup);
        assert!(
            screen.contains("> cypherpunkdeb  100.101.102.103"),
            "{screen}"
        );
        setup.handle_key(key(KeyCode::Down));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Connections);
        assert_eq!(
            setup
                .finder_there
                .as_ref()
                .map(|search| search.host.as_str()),
            Some("100.101.102.104")
        );
        assert!(setup_text(&setup).contains("on laptop (100.101.102.104)..."));
        setup.list_tailscale = || Err("Tailscale is not installed or not on the PATH".into());
        setup.handle_key(key(KeyCode::Char('T')));
        while setup.tailscale_rx.is_some() {
            setup.poll_local_node();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(setup_text(&setup).contains("Tailscale is not installed or not on the PATH."));
        setup.handle_key(key(KeyCode::Esc));
        assert_eq!(setup.step, SetupStep::Connections);
    }

    // What: C on a saved node opens its cookie file's field; the file is
    // saved owner-only for that node's host and port and used at once; an
    // empty field removes it; C off a saved node explains itself.
    // Look here if: the CookieFile field changes.
    #[test]
    fn a_saved_node_gets_its_cookie_file() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-tui-cookie-{}-{}",
            std::process::id(),
            rand::random::<u32>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let cookie = dir.join(".cookie");
        std::fs::write(&cookie, "__cookie__:77").unwrap();
        let mut setup = setup_for(MiningMode::Asic);
        setup.cookies_path = Some(dir.join("pickaxe.node-cookies.json"));
        setup
            .sources
            .put(
                MiningNetwork::Chipnet,
                ConnectionKind::Node,
                None,
                "http://192.0.2.10:8332",
            )
            .unwrap();
        setup.connection_kind = ConnectionKind::Node;
        setup.step = SetupStep::Connections;
        setup.connection_selected = 1;
        setup.handle_key(key(KeyCode::Char('c')));
        assert!(
            setup.status_line.contains("Choose a saved node"),
            "{}",
            setup.status_line
        );
        setup.connection_selected = 0;
        setup.handle_key(key(KeyCode::Char('c')));
        assert_eq!(setup.editing, Some(TextField::CookieFile));
        type_text(&mut setup, &format!("\"{}\"", cookie.display()));
        assert!(setup_text(&setup).contains("Cookie file for 192.0.2.10:8332"));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.editing, None);
        assert!(
            setup.status_line.contains("logs in to 192.0.2.10:8332"),
            "{}",
            setup.status_line
        );
        let saved =
            crate::config::NodeCookies::load_optional(setup.cookies_path.as_deref().unwrap())
                .unwrap();
        assert_eq!(saved.get("192.0.2.10", 8332), Some(cookie.as_path()));
        // The field opens with the saved file; emptied, it removes it.
        setup.handle_key(key(KeyCode::Char('C')));
        assert_eq!(setup.text_input, cookie.display().to_string());
        setup.text_input.clear();
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.cookies.as_ref().unwrap().cookies.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    // What: opening the BCH node list checks every saved node of the network
    // on its own thread; each line says "checking…" until its check reports,
    // then what it found, never with the node's login.
    // Look here if: check_saved_nodes or the node list's lines change.
    #[test]
    fn saved_nodes_show_their_checks() {
        let mut setup = setup_for(MiningMode::Asic);
        for node in [
            "http://user:secret@192.168.0.55:48332",
            "http://127.0.0.1:48332",
        ] {
            setup
                .sources
                .put(MiningNetwork::Chipnet, ConnectionKind::Node, None, node)
                .unwrap();
        }
        setup.check_node = |url, _| {
            if url.contains("192.168.0.55") {
                crate::node::NodeCheck::NoAnswer("connect: timed out".into())
            } else {
                crate::node::NodeCheck::WrongChain("testnet4, not Chipnet".into())
            }
        };
        setup.connection_kind = ConnectionKind::Node;
        setup.step = SetupStep::Connections;
        setup.check_local_node();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while setup.node_checks.len() < 2 && std::time::Instant::now() < deadline {
            setup.poll_local_node();
            thread::sleep(Duration::from_millis(10));
        }
        let screen = setup_text(&setup);
        assert!(
            screen.contains("no answer (connect: timed out)"),
            "{screen}"
        );
        assert!(
            screen.contains("testnet4, not Chipnet: Pickaxe cannot use it"),
            "{screen}"
        );
        assert!(!screen.contains("secret"), "{screen}");
    }

    /// Waits for the background check for a node on this computer.
    fn finish_local_node_check(setup: &mut SetupFlow) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while setup.checking_local_node() {
            assert!(Instant::now() < deadline, "local node check never finished");
            thread::sleep(Duration::from_millis(2));
            setup.poll_local_node();
        }
    }

    #[test]
    fn the_node_list_offers_a_node_found_on_this_computer() {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        setup.config.set_network(MiningNetwork::Chipnet);
        setup.probe_local_node = |network| {
            assert_eq!(network, MiningNetwork::Chipnet);
            crate::node::LocalNode::Found(crate::node::NodeInfo {
                client: "Bitcoin Cash Node 29.1.0".into(),
                chain: "chip".into(),
                blocks: 326900,
                headers: 326900,
                syncing: false,
                progress: 1.0,
            })
        };
        setup.open_settings(SettingsRow::Node);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Connections);
        finish_local_node_check(&mut setup);

        // The cursor moved from "+ add node" to the node found, so Enter
        // saves it for every profile on Chipnet.
        let screen = setup_text(&setup);
        assert!(
            screen.contains(
                "> Use the node on this PC: Bitcoin Cash Node 29.1.0 · synced at height 326900"
            ),
            "{screen}"
        );
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.status_line.contains("Added the BCH node on this PC"));
        assert_eq!(
            setup
                .sources
                .list(MiningNetwork::Chipnet, ConnectionKind::Node),
            ["http://127.0.0.1:48332"]
        );
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://127.0.0.1:48332"]
        );
        let screen = setup_text(&setup);
        assert!(!screen.contains("Use the node on this PC"));
        assert!(screen
            .contains("On this PC: Bitcoin Cash Node 29.1.0 · synced at height 326900 (saved)"));

        // A node on the other network is not offered.
        setup
            .sources
            .remove(MiningNetwork::Chipnet, ConnectionKind::Node, 0);
        setup.probe_local_node = |_| {
            crate::node::LocalNode::Found(crate::node::NodeInfo {
                client: "Bitcoin Cash Node 29.1.0".into(),
                chain: "main".into(),
                blocks: 900000,
                headers: 900000,
                syncing: false,
                progress: 1.0,
            })
        };
        setup.open_settings(SettingsRow::Node);
        setup.handle_key(key(KeyCode::Enter));
        finish_local_node_check(&mut setup);
        assert!(setup.local_node_offer().is_none());
        assert!(setup_text(&setup).contains("is not on Chipnet"));

        // A node that wants its login, and no node at all, are explained.
        setup.probe_local_node = |_| crate::node::LocalNode::NeedsLogin;
        setup.open_settings(SettingsRow::Node);
        setup.handle_key(key(KeyCode::Enter));
        finish_local_node_check(&mut setup);
        let screen = setup_text(&setup);
        assert!(screen.contains("wants its RPC login"), "{screen}");
        assert!(screen.contains("http://USER:PASSWORD@127.0.0.1:48332"));
        setup.probe_local_node = |_| crate::node::LocalNode::Missing;
        setup.open_settings(SettingsRow::Node);
        setup.handle_key(key(KeyCode::Enter));
        finish_local_node_check(&mut setup);
        let screen = setup_text(&setup);
        assert!(screen.contains("No BCH node answers on this PC (127.0.0.1:48332)."));
        assert!(screen.contains("server=1 and chipnet=1"));
        assert_eq!(setup.handle_key(key(KeyCode::Down)), SetupAction::Continue);
        assert_eq!(setup.connection_selected, 0);
    }

    /// What a Bitcoin Cash Node on this computer says on `network`.
    fn here_info(
        network: MiningNetwork,
        blocks: u64,
        headers: u64,
        progress: f64,
    ) -> crate::node::NodeInfo {
        crate::node::NodeInfo {
            client: "Bitcoin Cash Node 29.1.0".into(),
            chain: match network {
                MiningNetwork::Mainnet => "main",
                MiningNetwork::Chipnet => "chip",
            }
            .into(),
            blocks,
            headers,
            syncing: blocks < headers,
            progress,
        }
    }

    /// A synced BCHN on this computer at its default port that passes its
    /// full check (chain, login, gettxout).
    fn synced_node_here(setup: &mut SetupFlow) {
        setup.probe_local_node =
            |network| crate::node::LocalNode::Found(here_info(network, 326_900, 326_900, 1.0));
        setup.check_node = |url, network| {
            if url == crate::node::local_node_url(network) {
                crate::node::NodeCheck::Ready {
                    info: here_info(network, 326_900, 326_900, 1.0),
                    follows_photon: true,
                }
            } else {
                crate::node::NodeCheck::NoAnswer("not checked in tests".into())
            }
        };
    }

    /// Waits for the looks at this computer (its node and the search).
    fn finish_looks_here(setup: &mut SetupFlow) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while setup.looking_here() || setup.checking_local_node() {
            assert!(Instant::now() < deadline, "the looks here never finished");
            thread::sleep(Duration::from_millis(2));
            setup.poll_local_node();
        }
    }

    /// The setup drawn wide enough that no row wraps.
    fn wide_text(setup: &SetupFlow) -> String {
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(240, 60)).unwrap();
        terminal.draw(|frame| render_setup(frame, setup)).unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>()
    }

    /// A Chipnet GPU setup whose new profiles start on Chipnet, saving its
    /// connections at a path that does not exist yet.
    fn setup_here() -> (SetupFlow, PathBuf) {
        let mut setup = setup_for(MiningMode::Gpu);
        setup.base_config = setup.config.clone();
        let path = std::env::temp_dir().join(format!(
            "pickaxe-local-first-{}-{}.json",
            std::process::id(),
            rand::random::<u32>()
        ));
        setup.sources_path = Some(path.clone());
        (setup, path)
    }

    // What: a new profile on a computer whose node is synced, proven and
    // logged in to with its cookie takes its jobs from that node first, the
    // Fulcrum servers as fallback, and the node row and list say so; nothing
    // is saved. An ASIC takes its templates from it, so Start needs no node
    // list, and Start waits for a look still under way.
    // Look here if: node_used_here, apply_connections, take_looks_here or
    // node_row change.
    #[test]
    fn a_synced_node_on_this_computer_is_used_first_by_a_new_profile() {
        let (mut setup, path) = setup_here();
        synced_node_here(&mut setup);
        setup.new_profile().unwrap();
        finish_looks_here(&mut setup);
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://127.0.0.1:48332"]
        );
        // For the session only: no list, profile or file changes.
        assert!(setup
            .sources
            .list(MiningNetwork::Chipnet, ConnectionKind::Node)
            .is_empty());
        assert_eq!(setup.profile_settings().node_rpc, None);
        assert!(!path.exists());
        setup.open_settings(SettingsRow::Node);
        assert_eq!(
            settings_line(&setup, SettingsRow::Node).1.text,
            "this computer's Bitcoin Cash Node (synced): used first; Fulcrum servers as fallback"
        );
        let screen = wide_text(&setup);
        assert!(
            screen.contains(
                "this computer's Bitcoin Cash Node (synced): used first; Fulcrum servers as fallback"
            ),
            "{screen}"
        );
        // The node list says so beside the node it offers to save.
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Connections);
        finish_looks_here(&mut setup);
        let screen = wide_text(&setup);
        assert!(
            screen.contains("Use the node on this PC: Bitcoin Cash Node 29.1.0 · synced"),
            "{screen}"
        );
        assert!(
            screen.contains(
                "Mining uses the node on this PC (127.0.0.1:48332) while no node is saved; saving \
                 it keeps it."
            ),
            "{screen}"
        );

        // An ASIC takes its templates from it: Start needs no node list.
        setup.mode = MiningMode::Asic;
        setup.config.payout_address = chipnet_payout(4);
        assert_eq!(
            settings_line(&setup, SettingsRow::Node).1.text,
            "this computer's Bitcoin Cash Node (synced): its templates are used"
        );
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://127.0.0.1:48332"]
        );

        // Start waits for a look still under way and uses what it finds.
        let (mut setup, _) = setup_here();
        synced_node_here(&mut setup);
        setup.probe_local_node = |network| {
            thread::sleep(Duration::from_millis(300));
            crate::node::LocalNode::Found(here_info(network, 326_900, 326_900, 1.0))
        };
        setup.new_profile().unwrap();
        setup.mode = MiningMode::Asic;
        setup.config.payout_address = chipnet_payout(4);
        assert_eq!(
            settings_line(&setup, SettingsRow::Node).1.text,
            "none saved for Chipnet; looking at this computer…"
        );
        setup.open_settings(SettingsRow::Start);
        assert!(setup.looking_here());
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://127.0.0.1:48332"]
        );
    }

    // What: a node the miner chose is kept: a node saved for the network or
    // --node-rpc comes instead of this computer's, which is then not used;
    // --source fulcrum keeps GPU jobs on Fulcrum, while an ASIC still takes
    // this computer's templates.
    // Look here if: node_chosen or node_row change.
    #[test]
    fn an_explicit_node_choice_is_kept() {
        let (mut setup, _) = setup_here();
        setup
            .sources
            .put(
                MiningNetwork::Chipnet,
                ConnectionKind::Node,
                None,
                "http://192.168.0.55:48332",
            )
            .unwrap();
        synced_node_here(&mut setup);
        setup.new_profile().unwrap();
        finish_looks_here(&mut setup);
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://192.168.0.55:48332"]
        );
        assert_eq!(
            settings_line(&setup, SettingsRow::Node).1.text,
            "1 saved for Chipnet; jobs come from your node first"
        );

        // --node-rpc wins too.
        setup
            .sources
            .remove(MiningNetwork::Chipnet, ConnectionKind::Node, 0);
        setup.overrides.node_rpc = Some("http://10.0.0.7:48332".into());
        setup.apply_connections().unwrap();
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://10.0.0.7:48332"]
        );
        assert_eq!(
            settings_line(&setup, SettingsRow::Node).1.text,
            "named on the command line; jobs come from it first"
        );

        // --source fulcrum keeps GPU jobs on Fulcrum.
        setup.overrides.node_rpc = None;
        setup.overrides.source = Some("fulcrum".into());
        setup.apply_connections().unwrap();
        assert!(setup.config.custom_node_endpoints().is_empty());
        setup.open_settings(SettingsRow::Node);
        let screen = wide_text(&setup);
        assert!(
            screen.contains("none saved for Chipnet; jobs come from the Fulcrum servers"),
            "{screen}"
        );
        setup.mode = MiningMode::Asic;
        setup.config.payout_address = chipnet_payout(4);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://127.0.0.1:48332"]
        );
    }

    // What: a node on this computer that is still syncing is not used: the
    // row and the node list show how far it is, GPU jobs stay on the Fulcrum
    // servers and an ASIC's Start goes to the node list. Looked at again
    // once synced (the node list, or the next setup), it is used.
    // Look here if: nodes_here or node_here_row change.
    #[test]
    fn a_syncing_node_on_this_computer_is_not_used_yet() {
        let (mut setup, _) = setup_here();
        synced_node_here(&mut setup);
        setup.probe_local_node =
            |network| crate::node::LocalNode::Found(here_info(network, 205_000, 326_900, 0.634));
        setup.new_profile().unwrap();
        finish_looks_here(&mut setup);
        assert!(setup.config.custom_node_endpoints().is_empty());
        setup.open_settings(SettingsRow::Node);
        let screen = wide_text(&setup);
        assert!(
            screen.contains(
                "this computer's Bitcoin Cash Node (syncing 63%): jobs come from the Fulcrum \
                 servers until it is synced"
            ),
            "{screen}"
        );
        setup.handle_key(key(KeyCode::Enter));
        finish_looks_here(&mut setup);
        let screen = wide_text(&setup);
        assert!(
            screen.contains("syncing, height 205000 of 326900 (63%)"),
            "{screen}"
        );
        assert!(
            screen.contains(
                "The node on this PC is syncing (63%): mining uses it from the first start after \
                 it is synced."
            ),
            "{screen}"
        );
        // An ASIC waits for it: Start goes to the node list.
        setup.mode = MiningMode::Asic;
        setup.config.payout_address = chipnet_payout(4);
        assert_eq!(
            settings_line(&setup, SettingsRow::Node).1.text,
            "this computer's Bitcoin Cash Node (syncing 63%): used once it is synced"
        );
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert_eq!(setup.step, SetupStep::Connections);
        assert!(setup.config.custom_node_endpoints().is_empty());
        // Synced now: the node list looks again, and Start uses it.
        synced_node_here(&mut setup);
        setup.check_local_node();
        finish_looks_here(&mut setup);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://127.0.0.1:48332"]
        );
    }

    // What: a Fulcrum server found on this computer is tried after the saved
    // servers and before the built-in ones, unless --fulcrum names the
    // servers; the Fulcrum row and list say so, and nothing is saved.
    // Look here if: fulcrum_used_here or fulcrum_row change.
    #[test]
    fn a_fulcrum_on_this_computer_is_tried_before_the_built_in_servers() {
        let (mut setup, path) = setup_here();
        setup.find_here = |_| {
            vec![crate::node_find::Found::Fulcrum {
                url: "tcp://127.0.0.1:64001".into(),
                report: Ok(crate::node_find::FulcrumReport {
                    server: "Fulcrum 2.1.4".into(),
                    height: 320_000,
                }),
            }]
        };
        setup.new_profile().unwrap();
        finish_looks_here(&mut setup);
        let builtin: Vec<String> = crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP
            .iter()
            .map(|url| (*url).to_owned())
            .collect();
        let endpoints = setup.config.electrum_endpoints();
        assert_eq!(endpoints[0], "tcp://127.0.0.1:64001");
        assert_eq!(endpoints[1..], builtin[..]);
        assert!(setup
            .sources
            .list(MiningNetwork::Chipnet, ConnectionKind::Fulcrum)
            .is_empty());
        assert_eq!(setup.profile_settings().fulcrum, None);
        assert!(!path.exists());
        setup.open_settings(SettingsRow::Fulcrum);
        let screen = wide_text(&setup);
        assert!(
            screen.contains(&format!(
                "this computer's Fulcrum first, then {} built-in servers (Chipnet)",
                builtin.len()
            )),
            "{screen}"
        );
        setup.handle_key(key(KeyCode::Enter));
        let screen = wide_text(&setup);
        assert!(
            screen.contains(
                "Add from this PC: Fulcrum 2.1.4 at tcp://127.0.0.1:64001 · height 320000 · tried \
                 before the built-in ones"
            ),
            "{screen}"
        );

        // A saved server stays first.
        setup
            .sources
            .put(
                MiningNetwork::Chipnet,
                ConnectionKind::Fulcrum,
                None,
                "wss://fulcrum.example:50004",
            )
            .unwrap();
        setup.apply_connections().unwrap();
        assert_eq!(
            setup.config.electrum_endpoints()[..2],
            ["wss://fulcrum.example:50004", "tcp://127.0.0.1:64001"]
        );
        assert_eq!(
            settings_line(&setup, SettingsRow::Fulcrum).1.text,
            format!(
                "1 added, then this computer's Fulcrum, then {} built-in servers (Chipnet)",
                builtin.len()
            )
        );

        // --fulcrum names the servers alone.
        setup.overrides.fulcrum = Some("wss://cli.example:50004".into());
        setup.apply_connections().unwrap();
        assert_eq!(
            setup.config.custom_fulcrum_endpoints(),
            ["wss://cli.example:50004"]
        );
        assert_eq!(
            settings_line(&setup, SettingsRow::Fulcrum).1.text,
            format!("{} built-in servers · 1 added (Chipnet)", builtin.len())
        );
    }

    // What: a synced Knuth node on this computer (another port, no
    // gettxout) gives an ASIC its templates, but PHOTON keeps the Fulcrum
    // servers and the row says why.
    // Look here if: node_use, nodes_here or node_here_row change.
    #[test]
    fn knuth_on_this_computer_gives_asic_templates_but_not_photon_jobs() {
        let (mut setup, _) = setup_here();
        setup.find_here = |network| {
            vec![crate::node_find::Found::Node {
                url: "http://127.0.0.1:8332".into(),
                who: "Knuth (its default on every network)",
                check: crate::node::NodeCheck::Ready {
                    info: crate::node::NodeInfo {
                        client: "BCH node".into(),
                        ..here_info(network, 326_900, 326_900, 1.0)
                    },
                    follows_photon: false,
                },
            }]
        };
        setup.new_profile().unwrap();
        finish_looks_here(&mut setup);
        assert!(setup.config.custom_node_endpoints().is_empty());
        setup.open_settings(SettingsRow::Node);
        let screen = wide_text(&setup);
        assert!(
            screen.contains(
                "this computer's BCH node (synced) has no gettxout, which PHOTON needs: jobs come \
                 from the Fulcrum servers"
            ),
            "{screen}"
        );
        // An ASIC takes its templates from it.
        setup.mode = MiningMode::Asic;
        setup.config.payout_address = chipnet_payout(4);
        assert_eq!(
            settings_line(&setup, SettingsRow::Node).1.text,
            "this computer's BCH node (synced): its templates are used"
        );
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
        assert_eq!(
            setup.config.custom_node_endpoints(),
            ["http://127.0.0.1:8332"]
        );
        // Back to GPU mining: PHOTON's jobs leave it again.
        setup.mode = MiningMode::Gpu;
        setup.open_settings(SettingsRow::Start);
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup.config.custom_node_endpoints().is_empty());
    }

    #[test]
    fn setup_screens_render_their_choices() {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        for (step, expected) in [
            (SetupStep::Hardware, "ASIC mining"),
            (SetupStep::Network, "Chipnet"),
            (SetupStep::Token, "> PHOTON  GPU  available"),
            (SetupStep::Settings, "Start mining"),
            (SetupStep::Connections, "shared by all profiles"),
        ] {
            setup.step = step;
            let rendered = setup_text(&setup);
            assert!(rendered.contains(expected), "{step:?} missing {expected}");
        }
        setup.config.set_network(MiningNetwork::Chipnet);
        setup.step = SetupStep::Settings;
        assert!(setup_text(&setup).contains(&format!(
            "{} built-in servers · 0 added (Chipnet)",
            crate::protocol::CHIPNET_FULCRUM_WSS_BOOTSTRAP.len()
        )));
        setup.step = SetupStep::Connections;
        assert!(setup_text(&setup).contains("chipnet.bch.ninja"));
    }

    fn setup_with_saved_profile() -> (SetupFlow, RuntimeConfig) {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        let mut saved = RuntimeConfig::default();
        saved
            .set_payout("bitcoincash:zphqsyxwagf5z2mnl66p2e4r6tgvu48pqys3lr2frh".into())
            .unwrap();
        saved.set_intensity(70).unwrap();
        setup
            .profiles
            .upsert(
                None,
                "Rig A",
                SavedConfig::from_effective(
                    "cuda",
                    &crate::backend::DeviceSelection::Indices(vec![0]),
                    &saved,
                ),
            )
            .unwrap();
        setup.step = SetupStep::Profiles;
        (setup, saved)
    }

    #[test]
    fn saved_profile_opens_settings_ready_to_start() {
        let (mut setup, saved) = setup_with_saved_profile();
        assert!(setup_text(&setup).contains("GPU · Mainnet · PHOTON"));
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Settings);
        assert_eq!(setup.current_row(), SettingsRow::Start);
        assert_eq!(setup.profile_name_input, "Rig A");
        assert_eq!(setup.config.intensity, 70);
        assert_eq!(setup.config.payout_address, saved.payout_address);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);

        setup.step = SetupStep::Profiles;
        setup.overrides.intensity = Some(90);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.config.intensity, 90);
        setup.handle_key(key(KeyCode::Esc));
        assert_eq!(setup.step, SetupStep::Profiles);
    }

    #[test]
    fn setup_network_change_requires_a_matching_payout_before_start() {
        let (mut setup, saved) = setup_with_saved_profile();
        setup.handle_key(key(KeyCode::Enter));
        setup.open_settings(SettingsRow::Network);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Settings);
        assert_eq!(setup.active_profile, Some(0));
        assert_eq!(setup.config.network, MiningNetwork::Chipnet);
        assert_eq!(setup.config.payout_address, saved.payout_address);
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);
        assert!(setup.status_line.contains("bchtest:"));
        let chipnet =
            crate::tx::p2pkh_hash_to_cashaddr_for_network(&[0x42; 20], MiningNetwork::Chipnet)
                .unwrap();
        setup.config.set_payout(chipnet).unwrap();
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Complete);
    }

    #[test]
    fn profile_network_change_reloads_sources_and_invalidates_old_pot_reads() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-network-pot-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let mut setup = setup_for(MiningMode::Gpu);
        setup.profile_path = Some(dir.join("profiles.json"));
        setup.electric = true;
        setup.config.payout_address = chipnet_payout(5);
        setup.open_settings(SettingsRow::Network);
        setup.refresh_electric_pot();
        let old_pot = setup
            .electric_pot
            .as_ref()
            .unwrap()
            .1
            .as_ref()
            .unwrap()
            .clone();
        let old_key = std::fs::read(&old_pot.key).unwrap();
        let old_binding = setup.electric_pot.as_ref().unwrap().0.clone();
        setup.pot_balance = Some(Ok((10_000, 5)));
        setup.pot_warned = Some(old_binding.clone());
        let (send, receive) = mpsc::channel();
        setup.pot_read = Some((old_binding, receive));
        setup
            .sources
            .put(
                MiningNetwork::Mainnet,
                ConnectionKind::Fulcrum,
                None,
                "wss://main.example.test:50004",
            )
            .unwrap();
        setup.overrides.fulcrum = Some("wss://old-chipnet.example.test:50004".into());
        let payout = setup.config.payout_address.clone();

        setup.handle_key(key(KeyCode::Right));
        assert_eq!(setup.config.network, MiningNetwork::Mainnet);
        assert_eq!(setup.config.payout_address, payout);
        assert_eq!(
            setup.config.fulcrum_url.as_deref(),
            Some("wss://main.example.test:50004")
        );
        assert!(setup.pot_balance.is_none() && setup.pot_warned.is_none());
        assert!(setup.pot_read.is_none());
        assert!(send.send(Ok((999_999, 999))).is_err());
        assert!(setup.electric_pot.as_ref().unwrap().1.is_err());
        setup.open_settings(SettingsRow::Start);
        assert_eq!(setup.handle_key(key(KeyCode::Enter)), SetupAction::Continue);

        setup.config.payout_address =
            crate::config::reprefix_p2pkh_payout(&payout, MiningNetwork::Mainnet).unwrap();
        setup.refresh_electric_pot();
        let new_pot = setup.electric_pot.as_ref().unwrap().1.as_ref().unwrap();
        assert_ne!(new_pot.address, old_pot.address);
        assert_ne!(new_pot.key, old_pot.key);
        assert_eq!(std::fs::read(&old_pot.key).unwrap(), old_key);
        // Both keys belong to this test's newly created directory only.
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn saved_signed_pot_mode_without_its_marker_remains_the_default() {
        use crate::config::ElectricPotMode;
        let dir =
            std::env::temp_dir().join(format!("pickaxe-pot-choice-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let profiles = dir.join("config.profiles.json");
        // Earlier builds wrote `signed` for every profile that kept choices.
        std::fs::write(
            ProfileChoices::path(&profiles),
            r#"{"Old":{"electric_pot_mode":"signed","split":["PHOTON=80","ELECTRIC=20"]},
                "Kept":{"electric_pot_mode":"restricted"},
                "Chosen":{"electric_pot_mode":"signed","electric_pot_chosen":true}}"#,
        )
        .unwrap();
        let all = ProfileChoices::load(&profiles);
        assert_eq!(all["Old"].electric_pot(), None);
        assert_eq!(
            all["Kept"].electric_pot(),
            Some(ElectricPotMode::Restricted)
        );
        assert_eq!(all["Chosen"].electric_pot(), Some(ElectricPotMode::Signed));
        let mut setup = setup_for(MiningMode::Gpu);
        setup.apply_choices(&all["Chosen"]);
        assert_eq!(
            setup.config.electric_pot_choice(),
            Some(ElectricPotMode::Signed)
        );
        assert_eq!(
            setup.profile_choices().electric_pot(),
            Some(ElectricPotMode::Signed)
        );
        setup.apply_choices(&all["Old"]);
        assert_eq!(setup.config.electric_pot_choice(), None);
        let saved = serde_json::to_string(&setup.profile_choices()).unwrap();
        assert!(!saved.contains("electric_pot_chosen"), "{saved}");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn electric_setup_shows_the_previous_funded_pot_that_mining_uses() {
        let dir = std::env::temp_dir().join(format!(
            "pickaxe-previous-pot-setup-{:016x}",
            rand::random::<u64>()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let profiles = dir.join("config.profiles.json");
        let mut setup = setup_for(MiningMode::Gpu);
        setup.profile_path = Some(profiles.clone());
        setup.electric = true;
        setup.config.payout_address = chipnet_payout(5);
        setup.open_settings(SettingsRow::Network);
        // An existing user: the recovery key is already there.
        let (signed, key) = crate::electric::miner::default_pot(&setup.config, &profiles).unwrap();
        setup.refresh_electric_pot();
        let pot = setup.electric_pot.clone().unwrap().1.unwrap();
        assert!(pot.fallback && pot.checking && pot.key == key);
        let screen = setup_text(&setup);
        assert!(screen.contains("Checking which fee pot mines"), "{screen}");
        assert!(!screen.contains(&signed[..30]), "{screen}");
        setup.pot_reader = |_, _| Err("the chooser reads this pot".into());
        setup.pot_chooser = |_, _| Ok(((50_000, 12), Some("bchtest:previous-funded-pot".into())));
        let read = |setup: &mut SetupFlow| {
            setup.pot_balance = None;
            setup.poll_pot_balance();
            let deadline = Instant::now() + Duration::from_secs(5);
            while setup.pot_balance.is_none() {
                assert!(Instant::now() < deadline, "the pot was never read");
                std::thread::sleep(Duration::from_millis(5));
                setup.poll_pot_balance();
            }
        };
        read(&mut setup);
        let pot = setup.electric_pot.clone().unwrap().1.unwrap();
        assert_eq!(pot.address, "bchtest:previous-funded-pot");
        assert!(pot.previous && !pot.checking && !pot.qr.is_empty());
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 50)).unwrap();
        terminal.draw(|frame| render_setup(frame, &setup)).unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        for expected in [
            "Mining the previous funded pot",
            "until it is migrated.",
            "bchtest:previous-funded-pot",
            "Balance: 50000 sats",
        ] {
            assert!(screen.contains(expected), "{expected}: {screen}");
        }
        // Once the signed-claim pot mines again, it is shown.
        setup.pot_chooser = |_, _| Ok(((0, 0), None));
        read(&mut setup);
        let pot = setup.electric_pot.clone().unwrap().1.unwrap();
        assert_eq!(pot.address, signed);
        assert!(!pot.previous && !pot.checking);
        // A new user's pot has no previous pot to check for.
        let fresh = dir.join("fresh");
        std::fs::create_dir_all(&fresh).unwrap();
        let mut new_user = setup_for(MiningMode::Gpu);
        new_user.profile_path = Some(fresh.join("config.profiles.json"));
        new_user.electric = true;
        new_user.config.payout_address = chipnet_payout(6);
        new_user.open_settings(SettingsRow::Network);
        new_user.refresh_electric_pot();
        let pot = new_user.electric_pot.clone().unwrap().1.unwrap();
        assert!(!pot.fallback && !pot.checking && !pot.previous);
        // Both keys belong to this test's newly created directory only.
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn electric_and_split_setup_name_the_donation_they_actually_use() {
        let mut setup = setup_for(MiningMode::Gpu);
        setup.electric = true;
        setup.config.token_donation = Some(crate::donation::TokenDonation::from_bps(550));
        setup.open_settings(SettingsRow::TokenDonation);
        setup.handle_key(key(KeyCode::Enter));
        assert!(setup_text(&setup).contains("5.50% of ELECTRIC mining work"));
        setup.split = true;
        setup.electric = false;
        // Still open from above.
        setup.open_settings(SettingsRow::TokenDonation);
        assert!(setup_text(&setup).contains("PHOTON + ELECTRIC"));
        setup.handle_key(key(KeyCode::Left));
        assert_eq!(setup.config.token_donation.unwrap().bps(), 500);
    }

    #[test]
    fn profiles_can_be_renamed_and_deleted_after_confirmation() {
        let (mut setup, _) = setup_with_saved_profile();
        setup.handle_key(key(KeyCode::Char('r')));
        assert_eq!(setup.editing, Some(TextField::ProfileRename));
        setup.text_input = "Rig B".into();
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.profiles.profiles[0].name, "Rig B");

        setup.handle_key(key(KeyCode::Char('d')));
        assert!(setup.profile_delete_pending);
        assert!(setup_text(&setup).contains("[Y] delete"));
        setup.handle_key(key(KeyCode::Char('n')));
        assert!(!setup.profile_delete_pending);
        assert_eq!(setup.profiles.profiles.len(), 1);

        setup.handle_key(key(KeyCode::Char('d')));
        setup.handle_key(key(KeyCode::Char('y')));
        assert!(setup.profiles.profiles.is_empty());
        assert!(setup.status_line.contains("Deleted profile"));
        assert_eq!(setup.profile_selected, 0);
        // Only "+ New profile" remains, and it cannot be deleted.
        setup.handle_key(key(KeyCode::Char('d')));
        assert!(!setup.profile_delete_pending);
    }

    #[test]
    fn connections_are_validated_and_kept_per_network() {
        let devices = test_devices();
        let mut setup = SetupFlow::new(
            RuntimeConfig::default(),
            devices.clone(),
            BackendKind::Auto,
            &devices[..1],
        )
        .unwrap();
        setup.open_settings(SettingsRow::Fulcrum);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.step, SetupStep::Connections);
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.editing, Some(TextField::Connection));
        type_text(&mut setup, "https://wrong");
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.editing, Some(TextField::Connection));
        assert!(setup.status_line.contains("fulcrum URL"));
        setup.text_input = "wss://example.test:50004".into();
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(setup.editing, None);
        assert_eq!(
            setup.config.fulcrum_url.as_deref(),
            Some("wss://example.test:50004")
        );

        // The entry belongs to Mainnet only and comes back with it.
        setup.config.set_network(MiningNetwork::Chipnet);
        setup.apply_connections().unwrap();
        assert!(setup.config.fulcrum_url.is_none());
        setup.config.set_network(MiningNetwork::Mainnet);
        setup.apply_connections().unwrap();
        assert_eq!(
            setup.config.fulcrum_url.as_deref(),
            Some("wss://example.test:50004")
        );

        setup.handle_key(key(KeyCode::Up));
        setup.handle_key(key(KeyCode::Up));
        assert_eq!(setup.connection_selected, 0);
        setup.handle_key(key(KeyCode::Delete));
        assert!(setup.config.fulcrum_url.is_none());
        assert!(setup.status_line.contains("Removed from every profile"));

        setup.handle_key(key(KeyCode::Esc));
        assert_eq!(setup.current_row(), SettingsRow::Fulcrum);
        setup.handle_key(key(KeyCode::Down));
        assert_eq!(setup.current_row(), SettingsRow::Node);
        setup.handle_key(key(KeyCode::Enter));
        setup.handle_key(key(KeyCode::Enter));
        setup.text_input = "http://127.0.0.1:8332".into();
        setup.handle_key(key(KeyCode::Enter));
        assert_eq!(
            setup.config.node_url.as_deref(),
            Some("http://127.0.0.1:8332")
        );
        assert!(setup_text(&setup).contains("BCH nodes · Mainnet"));
    }

    #[test]
    /// Checks that palette parses shared runtime controls.
    fn palette_parses_shared_runtime_controls() {
        assert_eq!(
            parse_palette_command("intensity 75").unwrap(),
            PaletteCommand::SetIntensity(75)
        );
        assert_eq!(
            parse_palette_command("address bitcoincash:qexample").unwrap(),
            PaletteCommand::SetPayout("bitcoincash:qexample".into())
        );
        assert_eq!(
            parse_palette_command("endpoint wss://example.test:50004").unwrap(),
            PaletteCommand::SetEndpoint(Some("wss://example.test:50004".into()))
        );
        assert_eq!(
            parse_palette_command("endpoint clear").unwrap(),
            PaletteCommand::SetEndpoint(None)
        );
        assert_eq!(
            parse_palette_command("reconnect").unwrap(),
            PaletteCommand::Reconnect
        );
        assert_eq!(parse_palette_command("quit").unwrap(), PaletteCommand::Quit);
    }

    #[test]
    /// Checks that slash palette parses extended runtime commands.
    fn slash_palette_parses_extended_runtime_commands() {
        assert_eq!(
            parse_palette_command("/endpoint auto").unwrap(),
            PaletteCommand::SetEndpoint(None)
        );
        assert_eq!(
            parse_palette_command("/status").unwrap(),
            PaletteCommand::Status
        );
        assert_eq!(
            parse_palette_command("/config").unwrap(),
            PaletteCommand::Config
        );
        assert_eq!(
            parse_palette_command("/logs").unwrap(),
            PaletteCommand::Logs
        );
        assert_eq!(
            parse_palette_command("/devices").unwrap(),
            PaletteCommand::Devices
        );
        assert_eq!(
            parse_palette_command("/backend").unwrap(),
            PaletteCommand::Backend
        );
        assert_eq!(
            parse_palette_command("/benchmark").unwrap(),
            PaletteCommand::Benchmark
        );
    }

    #[test]
    /// Checks that command history is bounded and restores draft.
    fn command_history_is_bounded_and_restores_draft() {
        let snapshot = test_snapshot();
        let mut state = TuiState::new(&snapshot);
        for index in 0..(COMMAND_HISTORY_CAP + 8) {
            state.open_command("");
            state.command_input = format!("status {index}");
            let _ = state.finish_command();
        }
        assert_eq!(state.command_history.len(), COMMAND_HISTORY_CAP);
        assert_eq!(state.command_history.front().unwrap(), "status 8");
        assert_eq!(
            state.command_history.back().unwrap(),
            &format!("status {}", COMMAND_HISTORY_CAP + 7)
        );

        state.open_command("sta");
        state.history_previous();
        assert_eq!(
            state.command_input,
            format!("status {}", COMMAND_HISTORY_CAP + 7)
        );
        state.history_next();
        assert_eq!(state.command_input, "sta");
    }

    #[test]
    /// Checks that eighty column footer keeps slash command hint visible.
    fn eighty_column_footer_keeps_slash_command_hint_visible() {
        let snapshot = test_snapshot();
        let state = TuiState::new(&snapshot);
        let backend = ratatui::backend::TestBackend::new(80, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, &snapshot, &state))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("[/] command"));
    }

    #[test]
    /// Checks that the observation log line carries rates, churn, and winners.
    fn tui_status_line_reports_rates_churn_and_winners() {
        let mut snapshot = test_snapshot();
        snapshot.search.current_rate = 16_900_000.4;
        snapshot.search.rate = 16_800_000.0;
        snapshot.search.peak_rate = 17_000_000.0;
        snapshot.reconnects = 3;
        snapshot.endpoint_rotations = 1;
        snapshot.verified_winners = 5;
        snapshot.stale_winners = 2;
        snapshot.search.rejected_winners = 1;
        let line = tui_status_line(&snapshot);
        for field in [
            "rate=16900000 ",
            "avg_rate=16800000 ",
            "peak_rate=17000000 ",
            "reconnects=3 ",
            "rotations=1 ",
            "verified_winners=5 ",
            "stale_winners=2 ",
            "rejected_winners=1 ",
        ] {
            assert!(line.contains(field), "{field} missing from {line}");
        }
        assert!(line.starts_with("status "));
        assert!(!line.contains('\n'));
    }

    #[test]
    /// Checks the expected time between winners from the live target.
    fn expected_winner_seconds_follows_target_and_rate() {
        // Target 2^224 (LE byte 28 = 1): v3.2 needs a positive digest, so one
        // winner per 2^32 candidates.
        let mut target = [0u8; 32];
        target[28] = 1;
        let target = hex::encode(target);
        let seconds =
            expected_winner_seconds(&target, 2f64.powi(32) / 100.0, MiningNetwork::Mainnet)
                .unwrap();
        assert!((seconds - 100.0).abs() < 1e-6, "{seconds}");
        assert!(expected_winner_seconds(&target, 0.0, MiningNetwork::Mainnet).is_none());
        assert!(expected_winner_seconds("", 1.0, MiningNetwork::Mainnet).is_none());
        assert!(expected_winner_seconds(&"00".repeat(32), 1.0, MiningNetwork::Mainnet).is_none());
    }

    #[test]
    fn chipnet_live_target_odds_use_the_full_digest_range() {
        // The chipnet dashboard showed 1/5.2K for this live target. The
        // positive-digest covenant actually gives about 1/10.4K.
        let mut target =
            hex::decode("000653ac2450dad20d93e4c456b89bb5f915e110e5c3fec49f74cfb564310cfa")
                .unwrap();
        target.reverse();
        let target = hex::encode(target);
        let probability = win_probability(&target, MiningNetwork::Chipnet).unwrap();
        let candidates_per_win = 1.0 / probability;
        assert!(
            (10_300.0..10_400.0).contains(&candidates_per_win),
            "{candidates_per_win}"
        );
        // Win odds follow the deployment's proof rule
        // Mainnet runs the same v3.2 contract; only the retired v0 rule, which
        // ignores digest bit 255, wins twice as often.
        assert_eq!(
            win_probability(&target, MiningNetwork::Mainnet),
            Some(probability)
        );
        let v0_candidates_per_win = 1.0
            / win_probability_for_rule(&target, crate::protocol::MAINNET_V0_PHOTON.proof_rule)
                .unwrap();
        assert!((5_100.0..5_300.0).contains(&v0_candidates_per_win));

        let mut snapshot = test_snapshot();
        snapshot.network = MiningNetwork::Chipnet;
        snapshot.photon_target_le = target;
        snapshot.search.rate = 1.0e9;
        let odds = runtime_field_groups(&snapshot, 140)
            .into_iter()
            .find(|field| field.lines[0].spans[0].content.starts_with("Odds"))
            .unwrap();
        assert!(odds
            .lines
            .iter()
            .any(|line| line.spans[1].content.contains("10.4 K")));
    }

    // What: the Source row names where jobs come from (your node, Fulcrum,
    // or Fulcrum while the node is down with the time and next try), and
    // while the node is down a Node row gives the trouble and its reason;
    // the event log names the node going down and coming back, its address
    // redacted.
    // Look here if: the Source row, the Node row or the node events change.
    #[test]
    fn the_source_row_names_the_node_or_fulcrum_while_the_node_is_down() {
        let text = |snapshot: &RuntimeSnapshot, name: &str| {
            runtime_field_groups(snapshot, 160)
                .into_iter()
                .find(|field| field.lines[0].spans[0].content.starts_with(name))
                .map(|field| {
                    field
                        .lines
                        .iter()
                        .map(|line| line.spans[1].content.as_ref())
                        .collect::<String>()
                })
        };
        let mut snapshot = test_snapshot();
        snapshot.job_source = crate::job_source::JobSourceStatus::Node;
        assert!(text(&snapshot, "Source")
            .unwrap()
            .starts_with("your node · healthy"));
        assert!(text(&snapshot, "Node").is_none());
        snapshot.job_source = crate::job_source::JobSourceStatus::FulcrumNodeDown {
            down_secs: 250,
            next_try_secs: 25,
            trouble: crate::job_source::NodeTrouble::Down,
            reason: "connect: connection refused".into(),
        };
        let source = text(&snapshot, "Source").unwrap();
        assert!(
            source.starts_with("Fulcrum (node down 4m, next try in 25s) · healthy"),
            "{source}"
        );
        assert_eq!(
            text(&snapshot, "Node").unwrap(),
            "not answering: connect: connection refused"
        );
        assert_eq!(
            event_log_text(&RuntimeEvent::NodeBack {
                endpoint: "http://user:secret@127.0.0.1:8332".into()
            }),
            "back on your node http://127.0.0.1:8332"
        );
        assert!(event_log_text(&RuntimeEvent::NodeDown {
            reason: "timed out".into()
        })
        .contains("node down, mining from Fulcrum: timed out"));
    }

    // What: a coordinator shows each rig with when it was last heard, and
    // each of its GPUs under it: a healthy one at low priority, a hot one at
    // priority 2 with its temperature, rejected winners and error.
    // Look here if: the rig rows or the GPU rows change.
    #[test]
    fn the_coordinator_shows_each_rig_gpu_and_keeps_troubled_ones() {
        let healthy = crate::rigs::RigGpu {
            name: "RTX 3080".into(),
            backend: "cuda".into(),
            device: 0,
            pci_bus: Some(1),
            rate: 1.0e9,
            temperature_c: Some(60.0),
            fan_percent: Some(50.0),
            power_watts: Some(220.0),
            status: "mining".into(),
            winners: 2,
            rejected: 0,
            error: None,
        };
        let hot = crate::rigs::RigGpu {
            name: "RX 6800".into(),
            temperature_c: Some(91.0),
            rejected: 1,
            error: Some("rejected by the host".into()),
            ..healthy.clone()
        };
        let mut snapshot = test_snapshot();
        snapshot.rigs = Some(crate::rigs::RigSummary {
            listen: "0.0.0.0:3340".into(),
            connected: 1,
            gpus: 2,
            rate: 2.0e9,
            rigs: vec![crate::rigs::RigLine {
                name: "rack-1".into(),
                gpus: 2,
                rate: 2.0e9,
                last_seen_secs: 3,
                devices: vec![healthy, hot],
                ..crate::rigs::RigLine::default()
            }],
            ..crate::rigs::RigSummary::default()
        });
        let fields = runtime_field_groups(&snapshot, 200);
        let rows: Vec<(String, u8)> = fields
            .iter()
            .filter(|field| field.lines[0].spans[0].content.trim_end() == "    GPU")
            .map(|field| {
                (
                    field
                        .lines
                        .iter()
                        .map(|line| line.spans[1].content.as_ref())
                        .collect::<String>(),
                    field.priority,
                )
            })
            .collect();
        assert_eq!(rows.len(), 2, "{rows:?}");
        assert!(rows[0]
            .0
            .starts_with("RTX 3080 · mining · 1.00 GH/s · 60°C"));
        assert_eq!(rows[0].1, 6);
        assert!(rows[1].0.contains("91°C"));
        assert!(rows[1].0.contains("(rejected 1) · rejected by the host"));
        assert_eq!(rows[1].1, 2);
        let rig = fields
            .iter()
            .find(|field| field.lines[0].spans[0].content.trim_end() == "  Rig")
            .unwrap();
        assert!(rig.lines[0].spans[1].content.contains("seen 3s ago"));
    }

    #[test]
    fn paused_runtime_shows_last_active_gpu_rate() {
        let mut snapshot = test_snapshot();
        snapshot.network = MiningNetwork::Chipnet;
        snapshot.state = SupervisorState::Paused;
        snapshot.search.current_rate = 0.0;
        snapshot.search.active_rate = 1.23e9;
        snapshot.search.rate = 928_400.0;
        let hash_rate = runtime_field_groups(&snapshot, 140)
            .into_iter()
            .find(|field| field.lines[0].spans[0].content.starts_with("Hashrate"))
            .unwrap();
        let displayed = hash_rate
            .lines
            .iter()
            .map(|line| line.spans[1].content.as_ref())
            .collect::<String>();
        assert!(displayed.contains("now 0.00 H/s"), "{displayed}");
        assert!(displayed.contains("active GPU 1.23 GH/s"), "{displayed}");
        assert!(displayed.contains("wall avg 928.4 KH/s"), "{displayed}");
        assert!(!displayed.contains("peak"), "{displayed}");

        snapshot.network = MiningNetwork::Mainnet;
        let mainnet = runtime_field_groups(&snapshot, 140)
            .into_iter()
            .find(|field| field.lines[0].spans[0].content.starts_with("Hashrate"))
            .unwrap();
        let displayed = mainnet
            .lines
            .iter()
            .map(|line| line.spans[1].content.as_ref())
            .collect::<String>();
        assert!(displayed.contains("avg 928.4 KH/s · peak 0.00 H/s"));
        assert!(!displayed.contains("active GPU"));

        snapshot.network = MiningNetwork::Chipnet;
        snapshot.pending_winners = 1;
        snapshot.photon_target_le = "01".repeat(32);
        let rows = rendered_rows(&snapshot, 120, 40);
        assert!(rows
            .iter()
            .any(|row| row.contains("WINNER PENDING (GPU PAUSED)")));
        assert!(rows
            .iter()
            .any(|row| row.contains("waiting for winner resolution")));
    }

    #[test]
    fn runtime_view_lists_each_gpu_of_a_rig() {
        let mut snapshot = test_snapshot();
        let gpu = |backend, device, name: &str, temperature| crate::runtime::RuntimeGpu {
            backend,
            device,
            name: name.into(),
            telemetry: crate::telemetry::GpuTelemetry {
                temperature_c: Some(temperature),
                ..Default::default()
            },
            pci: None,
        };
        snapshot.gpus = vec![
            gpu(BackendKind::Cuda, 0, "RTX 5070 Ti", 71.0),
            gpu(BackendKind::Wgpu, 1, "Radeon 610M", 55.0),
        ];
        let search = |backend, device, active_rate, status| crate::search::GpuSearchStats {
            backend,
            device,
            candidates: 1,
            rate: active_rate,
            active_rate,
            winners: 0,
            rejected_winners: 0,
            status,
            last_error: None,
        };
        snapshot.search.gpus = vec![
            search(BackendKind::Cuda, 0, 1.45e9, GpuStatus::Mining),
            search(BackendKind::Wgpu, 1, 2.9e7, GpuStatus::Recovering),
        ];
        let state = TuiState::new(&snapshot);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 45)).unwrap();
        terminal
            .draw(|frame| render(frame, &snapshot, &state))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("2 GPUs"));
        assert!(rendered.contains("RTX 5070 Ti · cuda:0 · 1.45 GH/s · 71.0 C"));
        assert!(rendered.contains("Radeon 610M · wgpu:1 · 29.00 MH/s · 55.0 C"));
        assert!(rendered.contains("recovering"));
        assert!(rendered.contains("All GPUs"));
        let line = tui_status_line(&snapshot);
        assert!(line.contains(
            "pending_winners=0 gpus=cuda:0=1450000000/mining,wgpu:1=29000000/recovering height="
        ));
        assert_eq!(gpu_list(&snapshot), "CUDA:0 + WGPU:1");
    }

    #[test]
    /// Checks that runtime view renders shared gpu telemetry and efficiency.
    fn runtime_view_renders_shared_gpu_telemetry_and_efficiency() {
        let mut snapshot = test_snapshot();
        snapshot.search.current_rate = 500_000.0;
        snapshot.search.rate = 1.2e9;
        snapshot.search.peak_rate = 2.5e15;
        snapshot.search.rejected_winners = 2;
        snapshot.photon_target_le = "ab".repeat(32);
        snapshot.gpu_telemetry = crate::telemetry::GpuTelemetry {
            samples: 2,
            gpu_utilization_percent: Some(88.0),
            power_watts: Some(100.0),
            temperature_c: Some(72.0),
            vram_used_mib: Some(640.0),
            graphics_clock_mhz: Some(2_500.0),
            memory_clock_mhz: Some(8_100.0),
            fan_percent: Some(45.0),
        };
        let state = TuiState::new(&snapshot);
        let backend = ratatui::backend::TestBackend::new(120, 40);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, &snapshot, &state))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains("util 88.0%"));
        assert!(rendered.contains("72.0 C"));
        assert!(rendered.contains("100.0 W"));
        assert!(rendered.contains("5.0 K cand/s/W"));
        assert!(rendered.contains("core 2500 MHz"));
        assert!(rendered.contains("500.0 KH/s"));
        assert!(rendered.contains("1.20 GH/s"));
        assert!(rendered.contains("2.50 PH/s"));
        assert_eq!(rendered.matches("abababab").count(), 8, "full target");
        assert!(!rendered.contains("..."), "nothing is cut short");
        assert!(rendered.contains("reconnects"));
        assert!(
            rendered.contains("2 rejected"),
            "host-rejected GPU winners must be visible on the runtime dashboard"
        );
    }

    #[test]
    /// Checks that runtime view shows live intensity and reconnect counts.
    fn runtime_view_shows_live_intensity_and_reconnect_counts() {
        let mut snapshot = test_snapshot();
        snapshot.search.intensity = 30;
        snapshot.reconnects = 4;
        snapshot.endpoint_rotations = 2;
        snapshot.job_changes = 1;
        let mut state = TuiState::new(&snapshot);
        state.push_event(event_log_text(&RuntimeEvent::EndpointRotated {
            from: "wss://blackie.c3-soft.com:50004".into(),
            to: "wss://bch.soul-dev.com:50004".into(),
        }));
        let backend = ratatui::backend::TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| render(frame, &snapshot, &state))
            .unwrap();
        let width = 120usize;
        let rows = terminal
            .backend()
            .buffer()
            .content()
            .chunks(width)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>();
        assert!(rows.iter().any(|row| row.contains("30%")));
        assert!(
            rows.iter()
                .any(|row| row.contains("reconnects 4") && row.contains("rotations 2")),
            "reconnect and rotation counts must share one 120-column row: {rows:?}"
        );
        assert!(rows.iter().any(|row| row.contains("jobs 1")));
        let row_of = |needle: &str| rows.iter().position(|row| row.contains(needle)).unwrap();
        assert!(
            row_of("Hashrate ") < row_of("Wins ") && row_of("Wins ") < row_of("reconnects "),
            "hash rate, then winners, then connection counters: {rows:?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("supervising PHOTON state")),
            "startup event must fit on one events row"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains("switch ") && row.contains("->")),
            "peer switch must be visible on one events row: {rows:?}"
        );
    }

    #[test]
    fn advanced_settings_list_the_launchers_host_fee_read_only() {
        let host = "bitcoincash:qze95tc2dqrnltvxfa5yhunwx5952f34fvw4g6365k";
        let mut snapshot = test_snapshot();
        let mut state = TuiState::new(&snapshot);
        state.advanced_mode = true;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 40)).unwrap();
        let mut text = |snapshot: &RuntimeSnapshot| -> String {
            terminal
                .draw(|frame| render(frame, snapshot, &state))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        // No launcher host fee: no line.
        assert!(!text(&snapshot).contains("Host fee"));
        snapshot.host_fee = Some(crate::donation::host::HostShown::Used {
            bps: 250,
            address: host.into(),
        });
        let shown = text(&snapshot);
        assert!(
            shown.contains(&format!("Host fee   2.5% · {host}")),
            "{shown}"
        );
        assert!(!shown.contains("Show"), "{shown}");
        snapshot.host_fee = Some(crate::donation::host::HostShown::NotUsed);
        let shown = text(&snapshot);
        assert!(
            shown.contains("Host fee   not used in this mode"),
            "{shown}"
        );
    }

    #[test]
    fn advanced_settings_show_the_donation_and_its_default() {
        let mut snapshot = test_snapshot();
        snapshot.token_donation = crate::donation::TokenDonation::from_bps(550);
        let mut state = TuiState::new(&snapshot);
        state.advanced_mode = true;
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(140, 40)).unwrap();
        let screen = |terminal: &Terminal<ratatui::backend::TestBackend>| -> String {
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect()
        };
        // Unopened, the page names the donation but not its rate.
        terminal
            .draw(|frame| render(frame, &snapshot, &state))
            .unwrap();
        let text = screen(&terminal);
        assert!(text.contains("▸ Donation   [D]"), "{text}");
        assert!(!text.contains("Show"), "{text}");
        assert!(!text.contains("5.50%"), "{text}");
        // The page holds the session's settings too, not the donation alone.
        for expected in ["Intensity", "Fulcrum", "Network", "Settings [S]"] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        state.donation_shown = true;
        terminal
            .draw(|frame| render(frame, &snapshot, &state))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Advanced settings"), "{text}");
        assert!(text.contains("Donation   5.50%"), "{text}");

        assert!(!text.contains("Rigs join on"), "{text}");
        // A change shows beside the running donation until a restart.
        let mut changed = snapshot.clone();
        changed.next_donation = Some(crate::donation::TokenDonation::from_bps(600));
        assert_eq!(changed.saved_donation().bps(), 600);
        assert_eq!(snapshot.saved_donation().bps(), 550);
        terminal
            .draw(|frame| render(frame, &changed, &state))
            .unwrap();
        let text = screen(&terminal);
        assert!(
            text.contains("Donation   6.00% · restart to apply"),
            "{text}"
        );
        // A coordinator's start values.
        let mut pool = snapshot.clone();
        pool.gpus.clear();
        pool.rigs = Some(crate::rigs::RigSummary {
            listen: "0.0.0.0:3341".into(),
            public: true,
            fee_bps: Some(100),
            ..crate::rigs::RigSummary::default()
        });
        terminal.draw(|frame| render(frame, &pool, &state)).unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(text.contains("Rigs join on 0.0.0.0:3341"), "{text}");
        assert!(
            text.contains("fee 1.00% of each rig's mining time"),
            "{text}"
        );
        assert!(text.contains("This PC: only the rigs mine"), "{text}");
        // The main dashboard does not show the slider.
        state.advanced_mode = false;
        terminal
            .draw(|frame| render(frame, &snapshot, &state))
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect();
        assert!(!text.contains("Donation   5.50%"), "{text}");
    }

    #[test]
    fn a_coordinator_without_gpus_says_its_rigs_mine() {
        let mut snapshot = test_snapshot();
        snapshot.gpus.clear();
        snapshot.gpu_backend = crate::runtime::RIGS_ONLY.into();
        snapshot.rigs = Some(crate::rigs::RigSummary {
            listen: "0.0.0.0:3340".into(),
            key: "key".into(),
            connected: 1,
            gpus: 2,
            rate: 2.0e9,
            winners: 3,
            rejected: 0,
            rigs: vec![crate::rigs::RigLine {
                name: "rack-1".into(),
                gpus: 2,
                rate: 2.0e9,
                winners: 3,
                connected_secs: 120,
                ..crate::rigs::RigLine::default()
            }],
            public: false,
            fee_bps: None,
        });
        let rows = rendered_rows(&snapshot, 140, 40).join("\n");
        assert!(rows.contains("no GPU here · rigs mine"), "{rows}");
        assert!(rows.contains("2.00 GH/s from the rigs"), "{rows}");
        assert!(rows.contains("rack-1 · 2 GPUs"), "{rows}");
        assert!(!rows.contains("RIGS ONLY device"), "{rows}");
        assert_eq!(gpu_list(&snapshot), "none here; the rigs mine");
    }

    #[test]
    fn connection_info_shows_each_rig_command_and_suggests_tailscale() {
        use crate::reach::Interfaces;
        let mut snapshot = test_snapshot();
        snapshot.rigs = Some(crate::rigs::RigSummary {
            listen: "0.0.0.0:3340".into(),
            key: "KEY".into(),
            public: true,
            ..Default::default()
        });
        let page = |interfaces: Interfaces| {
            let mut state = TuiState::new(&snapshot);
            state.connect = Some(crate::rigs::join_lines(
                snapshot.rigs.as_ref().unwrap(),
                snapshot.network,
                interfaces,
            ));
            let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(160, 40)).unwrap();
            terminal
                .draw(|frame| render(frame, &snapshot, &state))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .chunks(160)
                .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
                .collect::<Vec<_>>()
                .join(
                    "
",
                )
        };
        let local = Some("192.168.0.160".parse().unwrap());
        let lan = page(Interfaces {
            local,
            tailscale: None,
        });
        assert!(lan.contains("How rigs join"), "{lan}");
        assert!(lan.contains("[1] your network"), "{lan}");
        assert!(
            lan.contains(
                "pickaxe mine --coordinator 192.168.0.160:3340 --coordinator-key KEY --address YOUR_BCH_ADDRESS"
            ),
            "{lan}"
        );
        assert!(lan.contains("in place of YOUR_BCH_ADDRESS"), "{lan}");
        assert!(lan.contains("Install Tailscale"), "{lan}");
        let tailnet = page(Interfaces {
            local,
            tailscale: Some("100.101.102.103".parse().unwrap()),
        });
        assert!(tailnet.contains("[2] Tailscale"), "{tailnet}");
        assert!(
            tailnet.contains("--coordinator 100.101.102.103:3340"),
            "{tailnet}"
        );
        assert!(!tailnet.contains("Install Tailscale"), "{tailnet}");
    }

    /// Renders the dashboard at `width` x `height` and returns its rows.
    fn rendered_rows(snapshot: &RuntimeSnapshot, width: u16, height: u16) -> Vec<String> {
        let state = TuiState::new(snapshot);
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, snapshot, &state))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect()
    }

    #[test]
    /// Checks that the runtime pane shows full values when maximized, wraps
    /// them under their label when narrower, and drops the least important
    /// rows when short.
    fn runtime_pane_adapts_to_window_size() {
        let mut snapshot = test_snapshot();
        // Little-endian bytes 00..1f read most-significant first as 1f..00.
        snapshot.photon_target_le = (0u8..32).map(|byte| format!("{byte:02x}")).collect();
        snapshot.baton_txid = "0123456789abcdef".repeat(4);
        snapshot.search.rate = 30e6;
        snapshot.last_error = Some("settlement preflight retry".into());
        let target = "1f1e1d1c 1b1a1918 17161514 13121110 0f0e0d0c 0b0a0908 07060504 03020100";

        let wide = rendered_rows(&snapshot, 220, 50);
        assert!(wide.iter().any(|row| row.contains(target)), "{wide:?}");
        let baton = format!("{}:0", snapshot.baton_txid);
        assert!(wide.iter().any(|row| row.contains(&baton)), "{wide:?}");

        let normal = rendered_rows(&snapshot, 120, 40);
        let first = normal
            .iter()
            .position(|row| row.contains("Target     1f1e1d1c 1b1a1918 17161514 13121110"))
            .unwrap_or_else(|| panic!("{normal:?}"));
        assert!(normal[first + 1].contains("           0f0e0d0c 0b0a0908 07060504 03020100"));
        assert!(normal.iter().any(|row| row.contains("1 win per ")));

        let short = rendered_rows(&snapshot, 120, 16);
        for kept in ["Hashrate", "Wins", "Last error"] {
            assert!(
                short.iter().any(|row| row.contains(kept)),
                "{kept}: {short:?}"
            );
        }
        for dropped in ["Clocks", "Baton", "Endpoint"] {
            assert!(
                !short.iter().any(|row| row.contains(dropped)),
                "{dropped}: {short:?}"
            );
        }
    }

    #[test]
    fn chart_history_samples_on_its_interval_and_stays_bounded() {
        let mut state = TuiState::new(&test_snapshot());
        let mut snapshot = test_snapshot();
        let start = Instant::now();
        state.record_sample(&snapshot, start);
        state.record_sample(&snapshot, start + Duration::from_secs(1));
        assert_eq!(state.history.len(), 1);
        for step in 1..=(HISTORY_CAP as u32 + 5) {
            snapshot.search.current_rate = f64::from(step);
            state.record_sample(&snapshot, start + HISTORY_SAMPLE_INTERVAL * step);
        }
        assert_eq!(state.history.len(), HISTORY_CAP);
        assert_eq!(
            state.history.back().map(|sample| sample.rate),
            Some((HISTORY_CAP + 5) as f64)
        );
    }

    #[test]
    fn chart_commands_parse() {
        let charts = |argument: &str| match parse_palette_command(argument) {
            Ok(PaletteCommand::Charts(request)) => Ok(request),
            Ok(other) => panic!("{argument}: {other:?}"),
            Err(error) => Err(error),
        };
        assert_eq!(charts("/chart"), Ok(ChartRequest::On));
        assert_eq!(charts("chart options"), Ok(ChartRequest::Options));
        assert_eq!(charts("chart on"), Ok(ChartRequest::On));
        assert_eq!(charts("graph off"), Ok(ChartRequest::Off));
        assert_eq!(
            charts("charts all"),
            Ok(ChartRequest::Show(ChartMetric::ALL.to_vec()))
        );
        assert_eq!(
            charts("chart add power, fan power"),
            Ok(ChartRequest::Add(vec![
                ChartMetric::Power,
                ChartMetric::Fan
            ]))
        );
        assert_eq!(
            charts("chart remove temp"),
            Ok(ChartRequest::Remove(vec![ChartMetric::Temperature]))
        );
        assert_eq!(
            charts("chart temp hash"),
            Ok(ChartRequest::Show(vec![
                ChartMetric::Temperature,
                ChartMetric::Hashrate
            ]))
        );
        assert!(charts("chart add").is_err());
        assert!(charts("chart bogus").is_err());
    }

    #[test]
    fn g_shows_hash_and_temperature_and_options_change_the_choice() {
        let mut state = TuiState::new(&test_snapshot());
        assert!(state.charts.is_empty(), "charts are off by default");
        state.apply_chart_request(ChartRequest::Toggle);
        assert_eq!(state.charts, DEFAULT_CHARTS.to_vec());

        state.apply_chart_request(ChartRequest::Add(vec![ChartMetric::Power]));
        assert_eq!(
            state.charts,
            vec![
                ChartMetric::Hashrate,
                ChartMetric::Temperature,
                ChartMetric::Power
            ]
        );
        state.apply_chart_request(ChartRequest::Remove(vec![ChartMetric::Temperature]));
        assert_eq!(
            state.charts,
            vec![ChartMetric::Hashrate, ChartMetric::Power]
        );

        state.apply_chart_request(ChartRequest::Toggle);
        assert!(state.charts.is_empty());
        state.apply_chart_request(ChartRequest::Toggle);
        assert_eq!(
            state.charts,
            vec![ChartMetric::Hashrate, ChartMetric::Power],
            "G brings back the last choice"
        );

        state.apply_chart_request(ChartRequest::Show(vec![
            ChartMetric::Temperature,
            ChartMetric::Hashrate,
        ]));
        assert_eq!(state.charts, DEFAULT_CHARTS.to_vec(), "fixed order");

        // The options menu: move to power, tick it, untick hash rate.
        state.apply_chart_request(ChartRequest::Options);
        assert_eq!(state.chart_options, Some(0));
        assert!(!state.chart_options_key(KeyCode::Char(' ')));
        assert_eq!(state.charts, vec![ChartMetric::Temperature]);
        state.chart_options_key(KeyCode::Down);
        state.chart_options_key(KeyCode::Down);
        state.chart_options_key(KeyCode::Char(' '));
        assert_eq!(
            state.charts,
            vec![ChartMetric::Temperature, ChartMetric::Power]
        );
        state.chart_options_key(KeyCode::Char('n'));
        assert!(state.charts.is_empty());
        state.chart_options_key(KeyCode::Char('a'));
        assert_eq!(state.charts, ChartMetric::ALL.to_vec());
        state.chart_options_key(KeyCode::Enter);
        assert_eq!(state.chart_options, None);
        assert!(
            !state.chart_options_key(KeyCode::Char('q')),
            "closed menu ignores keys"
        );
    }

    #[test]
    fn chart_options_menu_lists_every_chart_with_its_state() {
        let mut snapshot = test_snapshot();
        snapshot.gpu_telemetry.temperature_c = Some(70.0);
        let mut state = TuiState::new(&snapshot);
        state.record_sample(&snapshot, Instant::now());
        state.apply_chart_request(ChartRequest::Toggle);
        state.apply_chart_request(ChartRequest::Options);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(120, 30)).unwrap();
        terminal
            .draw(|frame| render(frame, &snapshot, &state))
            .unwrap();
        let rendered = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(rendered.contains(" Chart options "));
        assert!(rendered.contains("[x] Hashrate"));
        assert!(rendered.contains("[x] GPU temperature"));
        assert!(rendered.contains("[ ] GPU power  (not reported)"));
        assert!(rendered.contains("[ ] Core clock"));
    }

    #[test]
    fn charts_are_off_by_default_and_panes_never_pad_with_empty_rows() {
        let snapshot = test_snapshot();
        let rows = rendered_rows(&snapshot, 190, 50);
        assert!(
            !rows.iter().any(|row| row.contains("last 60 min")),
            "{rows:?}"
        );
        let runtime_bottom = rows
            .iter()
            .position(|row| row.contains("Last error"))
            .unwrap();
        assert!(rows[runtime_bottom + 1].starts_with("└"), "{rows:?}");
        assert!(
            rows[runtime_bottom + 2].contains("┌"),
            "footer follows the panes"
        );
    }

    /// Renders with the given charts selected.
    fn rendered_rows_with_charts(
        snapshot: &RuntimeSnapshot,
        charts: &[ChartMetric],
        width: u16,
        height: u16,
    ) -> Vec<String> {
        let mut state = TuiState::new(snapshot);
        state.record_sample(snapshot, Instant::now());
        state.apply_chart_request(ChartRequest::Show(charts.to_vec()));
        let mut terminal =
            Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|frame| render(frame, snapshot, &state))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .chunks(width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect()
    }

    #[test]
    fn charts_stack_top_to_bottom_in_the_chosen_order() {
        let mut snapshot = test_snapshot();
        snapshot.search.current_rate = 30e6;
        snapshot.gpu_telemetry.temperature_c = Some(71.0);
        snapshot.gpu_telemetry.power_watts = Some(95.0);
        snapshot.gpu_telemetry.gpu_utilization_percent = Some(99.0);
        snapshot.gpu_telemetry.graphics_clock_mhz = Some(2550.0);

        let rows = rendered_rows_with_charts(&snapshot, &ChartMetric::ALL, 190, 50);
        let row_of = |needle: &str| {
            rows.iter()
                .position(|row| row.contains(needle))
                .unwrap_or_else(|| panic!("{needle}: {rows:?}"))
        };
        let order = [
            row_of("Hashrate · 30.00 MH/s"),
            row_of("GPU temperature · 71 C"),
            row_of("GPU power · 95 W"),
            row_of("fan speed is not reported"),
            row_of("GPU utilization · 99%"),
            row_of("Core clock · 2550 MHz"),
        ];
        assert!(order.windows(2).all(|pair| pair[0] < pair[1]), "{rows:?}");
        assert_eq!(
            rows.iter().filter(|row| row.contains("now")).count(),
            1,
            "only the bottom chart has the time axis: {rows:?}"
        );
        assert!(
            rows.iter().any(|row| row.contains("Hashrate   ")),
            "runtime stays"
        );

        let chosen = rendered_rows_with_charts(
            &snapshot,
            &[ChartMetric::Temperature, ChartMetric::Hashrate],
            120,
            30,
        );
        let temp = chosen
            .iter()
            .position(|row| row.contains("GPU temperature · "))
            .unwrap();
        let hash = chosen
            .iter()
            .position(|row| row.contains("Hashrate · "))
            .unwrap();
        assert!(hash < temp, "charts keep the fixed order: {chosen:?}");
        assert!(!chosen.iter().any(|row| row.contains("GPU power")));
    }

    #[test]
    fn value_wrapping_never_drops_text() {
        assert_eq!(wrap_value("a · b · c", 20), vec!["a · b · c"]);
        assert_eq!(
            wrap_value("alpha · beta · gamma", 12),
            vec!["alpha · beta", "gamma"]
        );
        let txid = "ab".repeat(33);
        let rows = wrap_value(&txid, 40);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.concat(), txid);
        assert_eq!(rows[0].len(), rows[1].len());
        assert_eq!(group_digits(45_460_291_584), "45,460,291,584");
        assert_eq!(group_digits(999), "999");
        assert_eq!(format_duration(59_018.0), "16h 23m 38s");
        assert_eq!(format_duration(4_195.0), "1h 09m 55s");
        assert_eq!(format_duration(90_061.0), "1d 01h 01m");
        assert_eq!(format_duration(42.0), "42s");
        assert_eq!(format_si_count(126_400_000_000.0), "126.4 G");
        assert_eq!(nice_ceiling(34.5e6), 40e6);
        assert_eq!(nice_ceiling(31.42e6 * 1.1), 40e6);
        assert_eq!(nice_ceiling(0.0), 1.0);
        assert_eq!(nice_ceiling(2.0e3), 2.0e3);
    }

    #[test]
    /// Checks that palette rejects invalid intensity without touching runtime.
    fn palette_rejects_invalid_intensity_without_touching_runtime() {
        assert!(parse_palette_command("intensity 9").is_err());
        assert!(parse_palette_command("intensity 101").is_err());
        assert!(parse_palette_command("intensity nope").is_err());
    }

    #[test]
    /// Checks that endpoint redaction removes embedded credentials.
    fn endpoint_redaction_removes_embedded_credentials() {
        assert_eq!(
            redact_endpoint("wss://user:secret@example.test:50004"),
            "wss://example.test:50004"
        );
        assert_eq!(
            redact_endpoint("wss://example.test:50004"),
            "wss://example.test:50004"
        );
    }

    #[test]
    /// Checks that event history is bounded.
    fn event_history_is_bounded() {
        let snapshot = RuntimeSnapshot {
            state: SupervisorState::Mining,
            host_fee: None,
            gpu_backend: "cuda".into(),
            gpu_device: 2,
            gpus: Vec::new(),
            generation_id: 1,
            network: MiningNetwork::Mainnet,
            fee_scheme: crate::config::MiningToken::Photon
                .fee_policy(MiningNetwork::Mainnet)
                .scheme,
            payout_address: "bitcoincash:qexample".into(),
            endpoint: "wss://example.test".into(),
            height: 1,
            baton_txid: "00".repeat(32),
            baton_vout: 0,
            photon_target_le: String::new(),
            state_checks: 0,
            transient_refresh_failures: 0,
            transport_failures: 0,
            consecutive_refresh_failures: 0,
            source_degraded: false,
            job_changes: 0,
            reconnects: 0,
            endpoint_rotations: 0,
            stale_winners: 0,
            verified_winners: 0,
            pending_winners: 0,
            last_error: None,
            search: Default::default(),
            gpu_telemetry: Default::default(),
            rigs: None,
            job_source: Default::default(),
            started_at: 0,
            token_donation: crate::donation::TokenDonation::from_bps(400),
            donation_default: crate::donation::TokenDonation::from_bps(400),
            next_donation: None,
        };
        let mut state = TuiState::new(&snapshot);
        for i in 0..(EVENT_HISTORY_CAP + 20) {
            state.push_event(format!("event {i}"));
        }
        assert_eq!(state.events.len(), EVENT_HISTORY_CAP);
        assert_eq!(state.events.back().unwrap(), "event 115");
    }
}

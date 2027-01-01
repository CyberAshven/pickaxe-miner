//! Native node preflight and mining-server lifecycle. Reuse the terminal guard,
//! keep authority secrets private, and never print node credentials or payouts.

use super::{
    fleet::Fleet,
    panel::{DevicePanel, Selection},
    provider::{NativeNodeRpc, TemplateProvider, TemplateSource},
    server::{self, ServerConfig, ServerStats},
    telemetry::{AddressIssue, DeviceSnapshot},
    template::{compact_target, BchTemplate},
    view::{ConnectInfo, P2poolNode, PanelFrame, ServerControl, ServerFrame, ServerView},
};
use crate::{
    cli::StratumV2Command,
    config::{self, RuntimeConfig},
    donation::bch::BchDonation,
    p2pool::launch::Light,
    tui::TerminalSession,
};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    layout::{Constraint, Layout},
    style::{Modifier, Style},
    widgets::{Block, Paragraph, Row, Table, TableState, Wrap},
    Frame,
};
use serde::Deserialize;
use std::{
    fs,
    io::{Read, Write},
    net::TcpListener,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, RwLock,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// Set by the P2Pool service (`service::run`), whose stdout carries only
/// its own status lines: the server then writes its start line to stderr
/// and its status only to the status file.
static STDOUT_FOR_STATUS: AtomicBool = AtomicBool::new(false);

pub(crate) fn keep_stdout_for_status() {
    STDOUT_FOR_STATUS.store(true, Ordering::Relaxed);
}

fn stdout_kept_for_status() -> bool {
    STDOUT_FOR_STATUS.load(Ordering::Relaxed)
}

/// Runs a `stratum-v2` command. `profile` names the setup profile a server
/// started from (a donation changed on its Advanced page is
/// saved there too). A server shows in the view `view::show_servers_in`
/// set, when there is one, instead of the terminal.
pub fn run(
    action: StratumV2Command,
    config: &RuntimeConfig,
    config_path: &Path,
    no_tui: bool,
    json: bool,
    profile: Option<&str>,
) -> Result<(), String> {
    serve(
        action,
        config,
        config_path,
        no_tui,
        json,
        profile,
        super::view::shown_in(),
    )
}

/// `run`, with the view that takes the terminal dashboard's place.
fn serve(
    action: StratumV2Command,
    config: &RuntimeConfig,
    config_path: &Path,
    no_tui: bool,
    json: bool,
    profile: Option<&str>,
    view: Option<&dyn ServerView>,
) -> Result<(), String> {
    if let StratumV2Command::Status = action {
        print!("{}", super::status_report());
        return Ok(());
    }
    if let StratumV2Command::Watch = action {
        return watch(config_path);
    }
    // The flags that go together, checked before P2Pool
    // installs or starts.
    check_pool_flags(&action)?;
    // A view's Stop ends the server between its startup steps too, before
    // it takes the view's other requests; returning drops what started.
    let stop_asked = || view.is_some_and(ServerView::stop_requested);
    if stop_asked() {
        return Ok(());
    }
    // Your own P2Pool node, started here and mined at as this
    // server's pool under your share address.
    // With the operator's settings in P2Pool's own
    // configuration.
    let own_p2pool = match own_options(&action, config)? {
        Some(options) => Some(crate::p2pool::own::OwnNode::start(
            config,
            config_path,
            &options,
        )?),
        None => None,
    };
    // A Non-custodial Pool (or P2Pool v2): your own P2Pool
    // with --public; each miner mines there under their own payout.
    let pool_mode =
        own_p2pool.is_some() && matches!(&action, StratumV2Command::Serve { public: true, .. });
    let logins = |p2pool: bool| {
        pool_mode.then_some(super::sv1::MinerLogins {
            network: config.network,
            p2pool,
        })
    };
    if stop_asked() {
        return Ok(());
    }
    // Pool mode: SV1 devices mine at a remote SV2 pool through the adapter,
    // and no local node or SV2 server runs.
    let pools = match (&action, &own_p2pool) {
        // Your own P2Pool takes the difficulty of its own shares: devices
        // there never see the start difficulty.
        (_, Some(own)) => pool_upstreams(
            config,
            std::slice::from_ref(&own.url),
            &[],
            Some(&own.identity),
            None,
        )?
        .into_iter()
        .map(|pool| super::sv1::Upstream {
            miners: logins(true),
            ..pool
        })
        .collect(),
        (
            StratumV2Command::Serve {
                upstream,
                upstream_key,
                upstream_user,
                start_difficulty,
                ..
            },
            None,
        ) if !upstream.is_empty() => pool_upstreams(
            config,
            upstream,
            upstream_key,
            upstream_user.as_deref(),
            *start_difficulty,
        )?,
        _ => Vec::new(),
    };
    // Solo mining's fallback pools.
    // And your own P2Pool node's, where in a pool each
    // miner mines under their own payout.
    let fallbacks = match &action {
        StratumV2Command::Serve { fallback_pool, .. } if !fallback_pool.is_empty() => {
            fallback_upstreams(config, fallback_pool)?
                .into_iter()
                .map(|pool| super::sv1::Upstream {
                    miners: logins(false),
                    ..pool
                })
                .collect()
        }
        _ => Vec::new(),
    };
    // A public pool: each miner is paid at the address they connect with,
    // and the operator's fee comes off what the donation leaves.
    let public = match &action {
        StratumV2Command::Serve {
            public: true,
            pool_fee,
            pool_fee_mode,
            pool_fee_address,
            ..
        } => Some(super::payout::PublicPool {
            fee: pool_fee.filter(|rate| u16::from(*rate) > 0).map(|rate| {
                crate::donation::bch::PoolFee {
                    rate,
                    mode: pool_fee_mode.unwrap_or(crate::donation::bch::FeeMode::Coinbase),
                }
            }),
            address: config::validate_coinbase_address(
                config.network,
                pool_fee_address
                    .as_deref()
                    .unwrap_or(config.payout_address.as_str()),
            )
            .map_err(|_| "the pool fee address must be a q or p address on this network")?,
        }),
        _ => None,
    };
    // Join a pool with JD runs a node and a local server
    // What: with --job-declaration the miner's own node and a local server
    // run as in solo mining; the local server's jobs pay the pool's outputs
    // and are declared to the first pool, and the SV1 adapter tries the local
    // server first, then the pools' own jobs.
    // Why: the miner chooses the transactions while the pool still pays.
    // Look here if: Join a pool with Job Declaration starts without a node,
    // or devices never reach the local server.
    let declaring = matches!(
        &action,
        StratumV2Command::Serve {
            job_declaration: Some(_),
            ..
        }
    );
    if matches!(action, StratumV2Command::Serve { .. }) && (pools.is_empty() || declaring) {
        config::validate_payout_address(config.network, &config.payout_address)
            .map_err(|_| "a valid payout for the selected network is required")?;
    }
    // At a pool, merge-mined tokens need this node's own
    // templates (Job Declaration): without it the pool builds the blocks.
    if matches!(
        &action,
        StratumV2Command::Serve {
            merge_test_token: Some(_),
            ..
        }
    ) && !pools.is_empty()
        && !declaring
    {
        return Err(
            "--merge-test-token at a pool needs --job-declaration: without it the \
                    pool builds the blocks, so no token commitment can be added"
                .into(),
        );
    }
    // Template providers, tried before the nodes, told the
    // coinbase bytes this server may add (with the test token's when asked
    // for; its registry row decides the network, so mainnet refuses it).
    let (providers, test_token, claim_delay, safa_deployment) = match &action {
        StratumV2Command::Serve {
            template_provider,
            merge_test_token,
            claim_delay,
            safa_deployment,
            ..
        } => (
            template_provider
                .iter()
                .map(|text| super::tdp::client::TdpAddress::parse(text))
                .collect::<Result<Vec<_>, _>>()?,
            *merge_test_token,
            claim_delay
                .as_deref()
                .map(super::merge::hub::ClaimDelay::parse)
                .transpose()?
                .unwrap_or_default(),
            safa_deployment.clone(),
        ),
        _ => (Vec::new(), None, Default::default(), None),
    };
    // The tSAFA gate
    // What: tSAFA is merge-mined only from an explicit deployment file
    // (`--safa-deployment`), on Chipnet, with this server's own templates;
    // mainnet, a pool and the test token beside it are refused, and the
    // setup never offers it.
    // Why: tSAFA is for testing the claim path; no SAFA token is mined on
    // mainnet, and at a pool the pool builds the coinbase (a Pickaxe pool's
    // Job Declaration check knows no tSAFA row).
    // Look here if: tSAFA starts without its file, or anywhere but
    // Chipnet.
    let tokens = match (test_token, safa_deployment) {
        (Some(_), Some(_)) => {
            return Err(
                "--safa-deployment and --merge-test-token are one token each; use one".into(),
            )
        }
        (Some(difficulty), None) => Some(Arc::new(super::merge::hub::TokenHub::test_token(
            config.network,
            config_path.with_extension("sv2-token-proofs.json"),
            super::merge::hub::bits_for_difficulty(difficulty)?,
            claim_delay,
        )?)),
        (None, Some(path)) => {
            if config.network != config::MiningNetwork::Chipnet {
                return Err(
                    "--safa-deployment is Chipnet only: tSAFA is a test token, and no SAFA token is mined on mainnet"
                        .into(),
                );
            }
            if !pools.is_empty() {
                return Err(
                    "--safa-deployment mines this server's own templates (solo or --public), not at a pool"
                        .into(),
                );
            }
            // Every tSAFA claim output pays a script
            // of at most 35 bytes (P2PKH, P2SH20, P2SH32), as the covenant
            // checks: the payout, the donation and a public pool's fee
            // address must fit (an operator whose fee script did not could
            // not take tSAFA's fee slot). CashAddr scripts always do.
            let scripts = super::payout::scripts(
                config.network,
                &config.payout_address,
                public.as_ref().map(|pool| pool.address.as_str()),
            )?;
            if scripts
                .iter()
                .any(|script| script.len() > super::merge::safa_auxpow::MAX_PAYOUT_SCRIPT)
            {
                return Err(
                    "tSAFA claims pay scripts of at most 35 bytes; the payout, donation or pool fee address is longer"
                        .into(),
                );
            }
            let deployment = super::merge::safa_auxpow::Deployment::load(&path)?;
            Some(Arc::new(super::merge::hub::TokenHub::safa(
                config.network,
                config_path.with_extension("sv2-token-proofs.json"),
                deployment,
                claim_delay,
                config.electrum_endpoints(),
            )?))
        }
        (None, None) => None,
    };
    // An ASIC-exclusive token instead of BCH
    // What: `--asic-test-token` mines the Chipnet ASIC test token's simulated
    // thread with no node; `--asic-token` is refused while no token is
    // registered. The server then serves the token's jobs alone.
    // Why: ASIC-exclusive mining needs no BCH node; its jobs come from the
    // token's thread.
    // Look here if: token mode asks for a node, or starts on mainnet.
    let header_work = match &action {
        StratumV2Command::Serve {
            asic_token: Some(name),
            ..
        } => {
            return Err(format!(
                "no ASIC-exclusive token named {name} is registered on {} (none is yet)",
                config.network.as_str()
            ))
        }
        StratumV2Command::Serve {
            asic_test_token: Some(difficulty),
            ..
        } => Some(Arc::new(super::merge::source::HeaderWork::test_token(
            config.network,
            config_path.with_extension("sv2-token-proofs.json"),
            super::merge::hub::bits_for_difficulty(*difficulty)?,
            &config.payout_address,
        )?)),
        _ => None,
    };
    let reserve = super::tdp::reserve_for(tokens.is_some());
    if stop_asked() {
        return Ok(());
    }
    let node = if (pools.is_empty() || declaring) && header_work.is_none() {
        Some(preflight_sources(config, &providers, reserve)?)
    } else {
        None
    };
    if stop_asked() {
        return Ok(());
    }
    let serving = node.is_some() || header_work.is_some();
    // What: a launcher's host fee applies to BCH solo from your own node's
    // templates only: never at a pool, a public pool, your own P2Pool, under
    // Job Declaration or for an ASIC-exclusive token. There it is listed as
    // not used, without an error, since a launcher sets it for every mode.
    // Why: the owner's rule (2026-12-12).
    // Look here if: a host fee is paid outside BCH solo, or refused there.
    let host_solo = public.is_none()
        && pools.is_empty()
        && own_p2pool.is_none()
        && header_work.is_none()
        && !declaring
        && node.is_some();
    let host = if host_solo {
        crate::donation::host::for_session(config.network)?
    } else {
        None
    };
    let host_shown = crate::donation::host::HostShown::current(host);
    // The node's client and version, such as "Bitcoin Cash Node 29.1.0",
    // for check-node, the dashboard and the saved status.
    let node_client = node
        .as_ref()
        .and_then(|(nodes, _, _)| nodes.first())
        .and_then(|rpc| rpc.info().ok())
        .map(|info| info.client);
    // Whether the pool knows this server by another name than
    // the payout address, for the Advanced page.
    let custom_user = pool_mode
        || matches!(
            &action,
            StratumV2Command::Serve {
                upstream_user: Some(_),
                ..
            }
        );
    let StratumV2Command::Serve {
        listen,
        sv1_listen,
        donation,
        pool_tag,
        start_difficulty,
        tp_listen,
        accept_job_declaration,
        job_declaration,
        p2pool_prepare_api,
        p2pool_api,
        jd_verify_node,
        ..
    } = action
    else {
        if let Some((_, _, template)) = &node {
            println!(
                "{}",
                serde_json::json!({
                    "network":config.network.as_str(),"node":node_client,"template_height":template.height,
                    "transactions":template.transaction_count(),"bits":format!("{:08x}", template.bits),
                    "size_limit":template.size_limit,"ready":true,"mining":false,
                })
            );
        }
        return Ok(());
    };
    if let Some(api) = &p2pool_prepare_api {
        crate::p2pool::http::validate_preparation_url(api)?;
        if !declaring || pools.is_empty() || !fallbacks.is_empty() {
            return Err("P2Pool own templates need an upstream, Job Declaration and no pool-template fallback".into());
        }
    }
    // How long a coinbase the connected Stratum V1 devices read, for the jobs
    // that P2Pool prepares.
    let sv1_devices = super::coinbase_limit::Devices::default();
    // The pool's second node, which checks its payout answers
    // (VerifyPayoutOutputs): its address with its key, as a pool's.
    let jd_verify_node = jd_verify_node.as_deref().map(verify_node).transpose()?;
    if let Some(verify) = &jd_verify_node {
        if pools
            .iter()
            .any(|pool| crate::config::same_sv2_endpoint(&pool.address, &verify.address))
        {
            return Err(
                "--jd-verify-node must be a different address than the declaring pool".into(),
            );
        }
    }
    // The pool name under Job Declaration
    // What: a server that declares its jobs to a pool sends --pool-tag to it
    // as given, as the operator name (0x5052 or /jd_prepare) of the coinbase
    // tag a P2Pool pool writes, and writes no name into the coinbases itself.
    // Why: P2Pool fits the name by the shared tag rules into the scriptSig
    // it answers, after a head of only the height push and the node's flags.
    // Look here if: the blocks of a P2Pool pool name no operator, or the
    // name is refused under Job Declaration.
    let operator_name = pool_tag.clone().filter(|_| declaring).unwrap_or_default();
    let pool_tag = pool_tag.filter(|_| !declaring);
    // Where each device's difficulty starts.
    let share_target = match start_difficulty {
        None => compact_target(0x1b0ffff0)?,
        Some(difficulty) => difficulty_target(difficulty)?,
    };
    // The pool name in the coinbases this server builds: cut to fit or
    // left out, never refused (P2Pool fits its own with --own-p2pool).
    let pool_tag: Vec<u8> = {
        let fitted = config::fit_pool_tag(pool_tag.as_deref().unwrap_or_default());
        if let Some(change) = &fitted.change {
            eprintln!("Pool name: {change}");
        }
        fitted.tag.into_bytes()
    };
    let donation = Arc::new(RwLock::new(
        donation.unwrap_or(config.bch_donation).at_least_minimum(),
    ));
    // A public pool that accepts miners' own templates; with
    // Full-Template, its first node checks the declared ones
    // (validateblocktemplate).
    let declarator = match (accept_job_declaration, public.as_ref()) {
        (Some(mode), Some(public)) => {
            let accept = match mode {
                crate::cli::AcceptJobDeclaration::Coinbase => super::jd::AcceptJd::CoinbaseOnly,
                crate::cli::AcceptJobDeclaration::Full => super::jd::AcceptJd::FullTemplate,
                crate::cli::AcceptJobDeclaration::Both => super::jd::AcceptJd::Both,
            };
            let mut declarator = super::jd::server::Declarator::new(
                accept,
                config.network,
                public.clone(),
                donation.clone(),
            );
            if let Some(rpc) = node
                .as_ref()
                .and_then(|(nodes, _, _)| nodes.first())
                .filter(|_| accept.allows(true))
            {
                declarator = declarator
                    .with_validator(Arc::new(super::jd::server::NodeValidator::new(rpc.clone())));
            }
            Some(Arc::new(declarator))
        }
        (Some(_), None) => {
            return Err("accepting Job Declaration needs a public pool (--public)".into())
        }
        (None, _) => None,
    };
    // The source devices come back to from a pool: the node,
    // or Job Declaration (see `sv1::Preferred`).
    let preferred =
        (declaring || !fallbacks.is_empty()).then(|| Arc::new(super::sv1::Preferred::default()));
    // At a pool the donation is the setting's share of mining work (#### PR
    // #48) under the donation address, on a second channel at the same pool.
    let at_pools = |pools: Vec<super::sv1::Upstream>| -> Vec<super::sv1::Upstream> {
        pools
            .into_iter()
            .map(|pool| super::sv1::Upstream {
                donation: Some(donation_route(
                    config.network,
                    &pool.identity,
                    donation.clone(),
                )),
                prefer: preferred.clone(),
                ..pool
            })
            .collect()
    };
    // The TUI supplies a bare payout. Both JD recipients need
    // the explicit share-owner identity before connecting to BCH P2Pool.
    let pools = pools
        .into_iter()
        .map(|mut pool| {
            if p2pool_prepare_api.is_some() {
                pool.identity = p2pool_jd_identity(config.network, &pool.identity)?;
            }
            Ok(pool)
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut pools = at_pools(pools);
    let fallbacks = at_pools(fallbacks);
    // Failover for your own P2Pool node
    // What: with --fallback-pool, devices leave your own P2Pool node once it
    // has served no work (its light not green) for the solo fallback's 3 s
    // grace, take the first fallback pool that takes them, and come back
    // once it has served for 30 s without a break: `sv1::Preferred`, marked
    // from P2Pool's light by the dashboard loop below.
    // Why: the solo fallback's rule, with P2Pool as the source devices
    // prefer.
    // Look here if: devices stay on a P2Pool node that serves no work, or
    // bounce off it every 30 s.
    if own_p2pool.is_some() {
        for pool in &mut pools {
            pool.prefer = None;
            pool.serving = preferred.clone();
        }
    }
    // Back to the first --upstream: only where nothing else is preferred,
    // so Job Declaration and your own P2Pool keep their own return.
    if own_p2pool.is_none() && preferred.is_none() {
        prefer_first_upstream(&mut pools);
    }
    // What: where the SV2 listener binds: an explicit --listen in any mode,
    // else the 127.0.0.1:3336 default in node and pool modes only.
    // Why: with --upstream an explicit --listen opens the SV2 door, but the
    // default must never be auto-bound there — this computer can already
    // run a node whose P2Pool owns 3336.
    // Look here if: a mode binds 3336 without being asked to, or an
    // explicit --listen is ignored.
    let listen = listen.or_else(|| {
        (serving || pool_mode).then(|| "127.0.0.1:3336".parse().expect("static address"))
    });
    let listener = listen
        .map(TcpListener::bind)
        .transpose()
        .map_err(|_| "cannot bind mining listener")?;
    let bound = listener
        .as_ref()
        .map(TcpListener::local_addr)
        .transpose()
        .map_err(|_| "cannot read mining listener")?;
    let sv1_listener = sv1_listen
        .map(TcpListener::bind)
        .transpose()
        .map_err(|_| "cannot bind SV1 listener")?;
    let sv1_bound = sv1_listener
        .as_ref()
        .map(TcpListener::local_addr)
        .transpose()
        .map_err(|_| "cannot read SV1 listener")?;
    // The template listener, off unless asked for, and only
    // beside this server's own node.
    let tp_listener = tp_listen
        .filter(|_| node.is_some())
        .map(TcpListener::bind)
        .transpose()
        .map_err(|_| "cannot bind template listener")?;
    let tp_bound = tp_listener
        .as_ref()
        .map(TcpListener::local_addr)
        .transpose()
        .map_err(|_| "cannot read template listener")?;
    // What: the SV2 Noise key devices' handshakes are verified against.
    // Why: it exists exactly when an SV2 listener does — node and pool
    // modes as before, plus an adapter's door opened with --upstream
    // --listen (the first such run creates <config>.sv2-key, mode 0600).
    // Look here if: a mode has an SV2 listener without a key, or creates a
    // key with no listener to present it on.
    let authority_secret = listener
        .is_some()
        .then(|| load_authority(&config_path.with_extension("sv2-key")))
        .transpose()?;
    let public_key = authority_secret
        .as_ref()
        .map(server::authority_public)
        .transpose()?;
    // The SV1 adapter's upstreams: the pools in failover order, or this
    // server's own listener. Wildcard listeners are dialed through local
    // loopback, never via an arbitrary network route. The SV2 authority
    // remains pinned.
    let public_pool = public.clone();
    let upstreams = match (bound, public_key) {
        // Your own P2Pool node, then its fallback pools.
        _ if own_p2pool.is_some() => pools.iter().chain(&fallbacks).cloned().collect(),
        _ if !pools.is_empty() && !declaring => pools.clone(),
        (Some(mut local), Some(public)) => {
            if local.ip().is_unspecified() {
                local.set_ip(if local.is_ipv4() {
                    std::net::Ipv4Addr::LOCALHOST.into()
                } else {
                    std::net::Ipv6Addr::LOCALHOST.into()
                });
            }
            // A public pool's devices open their channel
            // under their own username.
            let mut list = vec![if public_pool.is_some() {
                super::sv1::Upstream::local_public(local, public)
            } else {
                super::sv1::Upstream::local(local, public)
            }
            // A token that fixes its version slot.
            .with_fixed_version(header_work.as_ref().is_some_and(|work| {
                work.token().params.version == super::merge::safa::VersionRule::Fixed
            }))
            .with_devices(p2pool_prepare_api.is_some().then(|| sv1_devices.clone()))];
            // Under Job Declaration the pools' own jobs follow;
            // in solo mining, the fallback pools.
            if declaring
                && p2pool_prepare_api.is_none()
                && !job_declaration.is_some_and(|mode| mode.requires_own_templates())
            {
                list.extend(pools.iter().cloned());
            }
            if p2pool_prepare_api.is_none()
                && !job_declaration.is_some_and(|mode| mode.requires_own_templates())
            {
                list.extend(fallbacks.iter().cloned());
            }
            list
        }
        _ => return Err("mining server unavailable".into()),
    };
    // The pools as the dashboard and status show them; never the identity.
    // A public pool says so on the dashboard, with its fee.
    // By its mode's name.
    let mode_name = match &own_p2pool {
        Some(own) if pool_mode && own.standalone => "Non-custodial Pool",
        Some(_) if pool_mode => "P2Pool v2",
        _ => "Public Solo Endpoint",
    };
    let pool_suffix = public_pool_suffix(public.as_ref(), mode_name);
    // Your own P2Pool node by name, not its local address.
    let pool_address = (!pools.is_empty()).then(|| match &own_p2pool {
        Some(own) if pool_mode => format!(
            "your P2Pool ({}; each miner under their own address)",
            own.tag()
        ),
        Some(own) => format!("your P2Pool node ({})", own.tag()),
        None => pools
            .iter()
            .map(|pool| pool.address.as_str())
            .collect::<Vec<_>>()
            .join(" → "),
    });
    // The node whose P2Pool screens `p` opens, if any.
    let p2pool_screens_api = p2pool_screens_api(
        own_p2pool.is_some(),
        p2pool_api.as_deref(),
        p2pool_prepare_api.as_deref(),
        pools.first(),
    )?;
    // What the server started with, for its Advanced page.
    let started = started_text(&Started {
        sv2: bound,
        sv1: sv1_bound,
        templates: tp_bound,
        start_difficulty: start_difficulty.unwrap_or(4096),
        join_start_difficulty: pools.first().and_then(|pool| pool.start_difficulty),
        // Under Job Declaration, the name sent to the pool.
        pool_tag: if declaring {
            operator_name.clone()
        } else {
            String::from_utf8_lossy(&pool_tag).into_owned()
        },
        pools: pool_address.clone(),
        custom_user,
        fee: public.as_ref().and_then(|public| {
            public.fee.map(|fee| {
                (
                    fee,
                    public.address.eq_ignore_ascii_case(&config.payout_address),
                )
            })
        }),
        job_declaration: declarator.as_ref().map(|declarator| declarator.accept),
        fallbacks: (!fallbacks.is_empty()).then(|| {
            fallbacks
                .iter()
                .map(|pool| pool.address.as_str())
                .collect::<Vec<_>>()
                .join(" → ")
        }),
        declaring: job_declaration.filter(|_| !pools.is_empty()),
        token: header_work.as_ref().map(|work| {
            let default = work.token().donation_default;
            (
                work.token().name,
                config.token_donation.unwrap_or(default),
                default,
            )
        }),
        host: host_shown.clone(),
    });
    if stop_asked() {
        return Ok(());
    }
    let stop = Arc::new(AtomicBool::new(false));
    crate::session_control::install_stop(&stop)?;
    // A view shows the server in the terminal's place, and prints nothing.
    let mut terminal = if no_tui || json || view.is_some() {
        None
    } else {
        Some(TerminalSession::enter()?)
    };
    let stats = Arc::new(Mutex::new(ServerStats::default()));
    // The Job Declaration uplink, to the pools in order.
    let mode = match job_declaration {
        Some(
            crate::cli::JobDeclarationMode::Coinbase
            | crate::cli::JobDeclarationMode::CoinbaseRequired,
        ) => super::jd::JdMode::CoinbaseOnly,
        _ => super::jd::JdMode::FullTemplate,
    };
    let uplink = (declaring && !pools.is_empty()).then(|| {
        let targets = pools
            .iter()
            .map(|pool| super::jd::client::JdTarget {
                address: pool.address.clone(),
                authority: pool.authority,
                identity: pool.identity.clone(),
                retry: Duration::from_secs(30),
                mode,
                p2pool_prepare_api: p2pool_prepare_api.clone(),
                required: p2pool_prepare_api.is_some()
                    || job_declaration.is_some_and(|mode| mode.requires_own_templates()),
                // The miner's donation at a Pickaxe
                // pool, never at BCH P2Pool (see `JdTarget::login`).
                pickaxe_donation: (p2pool_prepare_api.is_none()
                    && !super::sv1::names_donation(&pool.identity))
                .then(|| donation.clone()),
                operator_name: operator_name.clone(),
                verify: jd_verify_node.clone(),
                devices: sv1_devices.clone(),
            })
            .collect();
        if p2pool_prepare_api.is_some() {
            let address = crate::donation::bch::address(config.network);
            let share = crate::tx::p2pool_share_address(address)
                .expect("the configured donation address is a network-checked P2PKH");
            // The donation session runs only above 0% (see
            // `spawn_p2pool`).
            super::jd::client::spawn_p2pool(
                targets,
                format!("{address},p2p={share}"),
                donation.clone(),
                stop.clone(),
            )
        } else {
            super::jd::client::spawn(targets, stop.clone())
        }
    });
    let uplink_handle = uplink.as_ref().map(|(handle, _)| handle.clone());
    // The server's work: the nodes' (or providers') templates,
    // or an ASIC-exclusive token's thread.
    // The node's block notices: --node-zmq, or bitcoin.conf's
    // zmqpubhashblock for a node on this computer.
    let node_zmq = match (&config.node_zmq, node.is_some()) {
        (_, false) | (crate::config::NodeZmq::Off, _) => None,
        (crate::config::NodeZmq::At(url), true) => Some(url.clone()),
        (crate::config::NodeZmq::Auto, true) => config
            .custom_node_endpoints()
            .into_iter()
            .find_map(crate::node::zmq_block_url),
    };
    let work = match (node, header_work.as_ref()) {
        (Some((nodes, sources, _)), _) => Some((
            nodes
                .iter()
                .map(NativeNodeRpc::source_identity)
                .collect::<Result<Vec<_>, _>>()?,
            sources,
        )),
        (None, Some(work)) => Some((
            Vec::new(),
            vec![
                Box::new(super::merge::source::TokenSource::new(work.clone()))
                    as Box<dyn super::provider::TemplateSource>,
            ],
        )),
        (None, None) => None,
    };
    // What: which loop takes the SV2 listener: the door wherever devices
    // connect while this server mines somewhere else (a pool mode, or an
    // --upstream adapter's door), the server wherever jobs come from this
    // computer's own work.
    // Why: with --upstream --listen the door is the SV2 side of the proxy:
    // devices' handshakes end here and each login opens a channel to the
    // pool, so the adapter shows SV2 rows too.
    // Look here if: an --upstream --listen run starts no door, or a serving
    // mode's server lost its listener to the door.
    let door_on = listener.is_some() && (pool_mode || (!pools.is_empty() && !serving));
    let (listener, door_listener) = if door_on {
        (None, listener)
    } else {
        (listener, None)
    };
    let door = match (door_listener, authority_secret) {
        (Some(listener), Some(secret)) => {
            let (stop, stats, upstreams) = (stop.clone(), stats.clone(), upstreams.clone());
            Some(thread::spawn(move || {
                super::door::run(listener, upstreams, secret, stop, stats)
            }))
        }
        _ => None,
    };
    let worker = match (work, listener, authority_secret) {
        (Some((legacy_sources, sources)), Some(listener), Some(authority_secret)) => {
            // Difficulty 4096 is each device's starting target; vardiff then
            // moves it toward 20 shares a minute. No nominal device rate is
            // shown as measured.
            let settings = ServerConfig {
                network: config.network,
                payout: config.payout_address.clone(),
                authority_secret,
                share_target,
                journal_path: config_path.with_extension(if declaring {
                    "sv2-jd-blocks.json"
                } else {
                    "sv2-blocks.json"
                }),
                pool_tag: pool_tag.clone(),
                legacy_sources,
                public: public.clone(),
                host,
                donation: donation.clone(),
                tokens: tokens.clone(),
                relay_journal_path: Some(config_path.with_extension("sv2-relay-blocks.json")),
                // A pool's JD journal, for blocks found on
                // Full-Template declared jobs.
                declared_journal_path: declarator
                    .as_ref()
                    .map(|_| config_path.with_extension("sv2-jd-blocks.json")),
                declarator: declarator.clone(),
                uplink: uplink_handle.clone(),
                preferred: preferred.clone(),
                // The token's donation, or its default.
                token_donation: header_work.as_ref().map(|work| {
                    config
                        .token_donation
                        .unwrap_or(work.token().donation_default)
                }),
                header_work: header_work.clone(),
                node_zmq: node_zmq.clone(),
                // A public pool's leaf log.
                leaf_log_path: public
                    .as_ref()
                    .map(|_| config_path.with_extension("sv2-leaves.jsonl")),
                #[cfg(test)]
                allocation_phase: None,
            };
            let stop = stop.clone();
            let stats = stats.clone();
            Some(thread::spawn(move || {
                server::run_with(
                    server::Listeners {
                        devices: listener,
                        templates: tp_listener,
                    },
                    sources,
                    settings,
                    stop,
                    stats,
                )
            }))
        }
        _ => None,
    };
    let _primary_watch = super::sv1::watch_primary(&upstreams, stop.clone());
    let firmware = sv1_listener.map(|listener| {
        let stop = stop.clone();
        let stats = stats.clone();
        let upstreams = upstreams.clone();
        thread::spawn(move || super::sv1::run(listener, upstreams, stop, stats))
    });
    // Device reports every 15 seconds, outside the stats lock, from asic-rs
    // mixed with Pickaxe's own reader; all devices are asked in parallel.
    let fleet = Arc::new(Fleet::new());
    // The device logins the owner saved on the Device panel. A
    // logins file that cannot be read leaves the devices on their default
    // logins; mining is not affected.
    if let Err(error) = fleet.load_logins(config_path) {
        eprintln!("Device logins not loaded: {error}");
    }
    let reports = {
        let stop = stop.clone();
        let stats = stats.clone();
        let fleet = fleet.clone();
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let addresses = stats
                    .lock()
                    .map(|stats| stats.device_stats.addresses())
                    .unwrap_or_default();
                for (id, report) in fleet.poll(&addresses, &stop) {
                    if let Ok(mut stats) = stats.lock() {
                        stats.device_stats.set_report(id, report);
                    }
                }
                for _ in 0..150 {
                    if stop.load(Ordering::Relaxed) {
                        break;
                    }
                    thread::sleep(Duration::from_millis(100));
                }
            }
        })
    };
    // SV2 reference authority public-key encoding: version 1 (little endian),
    // 32-byte x-only key, Base58Check. Only the public key is displayed.
    let authority = public_key.map(|key| {
        let mut encoded = vec![1, 0];
        encoded.extend(key);
        stratum_core::bitcoin::base58::encode_check(&encoded)
    });
    // Tell the user where to point devices: a wildcard listener shows this
    // computer's address on the local network instead, and the Connection
    // info page (`i`) every address, Tailscale's included, ready to copy.
    let interfaces = crate::reach::Interfaces::detect();
    let devices_hint = device_hint(bound, sv1_bound, interfaces);
    // A view has its own Connection info, so no key to name.
    let devices_at = device_addresses(bound, sv1_bound, interfaces);
    let serve_mode = if pool_mode {
        ServeMode::P2PoolPool {
            standalone: own_p2pool.as_ref().is_some_and(|own| own.standalone),
        }
    } else if !pools.is_empty() {
        ServeMode::JoinPool
    } else if public_pool.is_some() {
        ServeMode::Public
    } else if let Some(work) = &header_work {
        ServeMode::Token(work.token().name)
    } else {
        ServeMode::Solo
    };
    // The overview's title names what devices mine.
    let dashboard_title = if header_work.is_some() {
        "Pickaxe · ASIC token mining"
    } else {
        "Pickaxe · BCH ASIC mining"
    };
    // For the Connection info page.
    let job_declaration_on = declaring || declarator.is_some();
    let result = (|| {
        if terminal.is_none() && view.is_none() {
            // The pool's identity may be a payout address: never printed.
            let mut started = serde_json::json!({"listen":bound.map(|address| address.to_string()),"sv1_listen":sv1_bound.map(|address| address.to_string()),"tp_listen":tp_bound.map(|address| address.to_string()),"authority":authority,"upstream":pool_address,"network":config.network.as_str(),"connect":connect_json(&connect_lines(bound, sv1_bound, authority.as_deref(), interfaces)),"templates":template_lines(tp_bound, interfaces).iter().map(|line| line.url.clone()).collect::<Vec<_>>()});
            // The launcher's host fee, once, when one was set.
            if let Some(host) = &host_shown {
                started["host_fee"] = serde_json::json!(host.to_string());
            }
            if stdout_kept_for_status() {
                eprintln!("{started}");
            } else {
                println!("{started}");
            }
        }
        let mut device_offset = 0usize;
        let mut setting_error = None;
        // A donation chosen on Advanced settings: saved, and mined from the
        // next start (see `step_donation`).
        let mut next_donation: Option<BchDonation> = None;
        // What U last said about Pickaxe's own update, until the next key.
        let mut update_said: Option<String> = None;
        let mut advanced = false;
        // Advanced settings show the donation once D opens it.
        let mut donation_shown = false;
        // The workers table opens first; Tab switches to the overview.
        let mut overview = false;
        let status_file = status_path(config_path);
        let mut status_saved: Option<Instant> = None;
        // The owner-only devices file the watch view controls
        // devices from; written whole, and only when it changes.
        let devices_file = devices_path(config_path);
        let devices_server = connect_lines(bound, sv1_bound, authority.as_deref(), interfaces);
        let mut devices_saved: Option<Vec<u8>> = None;
        // What: the workers page highlights one row, moved with the arrow
        // keys, PgUp/PgDn, Home and End and kept by its label; Enter (or c)
        // opens the Device panel for that row, online or offline.
        // Why: `c` opened the controls of the scroll position's row, and only
        // while it was online, so an offline device could not be restarted
        // and the row controlled was not always the one the user meant.
        // Look here if: Enter opens another device than the highlighted one,
        // or the highlight jumps when rows re-sort.
        let mut selection = Selection::default();
        let mut panel: Option<DevicePanel> = None;
        let mut connect: Option<ConnectPage> = None;
        // P2Pool's screens, which `p` opens over the dashboard.
        let mut p2pool_screens: Option<crate::p2pool::view::Screens> = None;
        // A view's Connection info, read again when the view asks, as
        // opening the page (`i`) does.
        let connect_page = |interfaces| ConnectPage {
            lines: connect_lines(bound, sv1_bound, authority.as_deref(), interfaces),
            templates: template_lines(tp_bound, interfaces),
            key: authority.clone(),
            mode: serve_mode,
            job_declaration: job_declaration_on,
            note: None,
        };
        let mut view_connect = view.map(|_| ConnectInfo::from(&connect_page(interfaces)));
        while !stop.load(Ordering::Relaxed)
            && worker.as_ref().is_none_or(|worker| !worker.is_finished())
        {
            if firmware.as_ref().is_some_and(|worker| worker.is_finished())
                || door.as_ref().is_some_and(|door| door.is_finished())
            {
                break;
            }
            // Devices leave your own P2Pool node for a
            // fallback pool while it is not green, and come back after it
            // has been green for 30 s.
            if let (Some(own), Some(preferred)) = (own_p2pool.as_ref(), preferred.as_ref()) {
                preferred.set(own.serving(), Instant::now());
            }
            let snapshot = stats
                .lock()
                .map_err(|_| "mining statistics unavailable")?
                .clone();
            let devices = snapshot.device_stats.snapshots(Instant::now());
            device_offset = device_offset.min(devices.len().saturating_sub(1));
            let donation_value = *donation
                .read()
                .map_err(|_| "donation setting unavailable")?;
            // The status the JSON mode prints is also saved once a second
            // beside the config, so `stratum-v2 watch` can show the workers
            // table of a server running as a service. It never holds payouts
            // or credentials, and a failed save never stops mining.
            let status = status_json(
                config.network.as_str(),
                pool_address.as_deref(),
                node_client.as_deref().filter(|_| snapshot.active_node == 0),
                &snapshot,
                donation_value,
                &devices,
            );
            if status_saved.is_none_or(|saved| saved.elapsed() >= Duration::from_secs(1)) {
                let _ = write_status(&status_file, &status);
                status_saved = Some(Instant::now());
                let list = devices_json(
                    &devices_server,
                    &snapshot.device_stats.private_addresses(Instant::now()),
                );
                if devices_saved.as_deref() != Some(list.as_slice())
                    && crate::config::write_private_atomic(&devices_file, &list).is_ok()
                {
                    devices_saved = Some(list);
                }
            }
            let texts = PageText {
                network: config.network.as_str(),
                pools: pool_address.as_deref(),
                declaring,
                node_client: node_client.as_deref(),
                snapshot: &snapshot,
                pool_suffix: &pool_suffix,
                sv2: bound,
                sv1: sv1_bound,
                setting_error,
                authority: authority.as_deref(),
            };
            if let Some(terminal) = terminal.as_mut() {
                let overview_text = texts.overview();
                let header = texts.header(&devices, &devices_hint);
                let lights = status_lights(
                    own_p2pool.as_ref(),
                    pool_address.is_some() && !declaring,
                    &snapshot,
                    &devices,
                );
                let lines: Vec<WorkerLine> = devices.iter().map(WorkerLine::from).collect();
                // The highlight follows its device's label.
                let labels: Vec<&str> = lines.iter().map(|line| line.label.as_str()).collect();
                selection.follow(&labels);
                terminal
                    .terminal
                    .draw(|frame| {
                        if let Some(open) = p2pool_screens.as_ref() {
                            open.draw(frame)
                        } else if let Some(page) = connect.as_ref() {
                            render_connect(frame, page)
                        } else if let Some(view) = panel.as_ref() {
                            super::panel::render(frame, view)
                        } else if advanced {
                            render_advanced(
                                frame,
                                donation_shown.then_some((donation_value, next_donation)),
                                setting_error,
                                &started,
                            )
                        } else if overview {
                            render_dashboard(
                                frame,
                                dashboard_title,
                                &overview_text,
                                &devices,
                                device_offset,
                                if p2pool_screens_api.is_some() {
                                    OVERVIEW_FOOTER_P2POOL
                                } else {
                                    OVERVIEW_FOOTER
                                },
                                &lights,
                            )
                        } else {
                            render_workers(
                                frame,
                                &header,
                                &lines,
                                &mut selection.table,
                                &serve_footer(update_said.as_deref(), p2pool_screens_api.is_some()),
                                &lights,
                            )
                        }
                    })
                    .map_err(|_| "cannot draw mining dashboard")?;
                if event::poll(Duration::from_millis(500)).map_err(|_| "cannot read terminal")? {
                    if let Event::Key(key) = event::read().map_err(|_| "cannot read terminal")? {
                        if key.kind == KeyEventKind::Press {
                            // P2Pool's screens take every key; Ctrl+C there
                            // stops the server as everywhere.
                            if let Some(open) = p2pool_screens.as_mut() {
                                match open.handle_key(key) {
                                    crate::p2pool::view::Step::Stay => {}
                                    crate::p2pool::view::Step::Back => p2pool_screens = None,
                                    crate::p2pool::view::Step::Quit => {
                                        stop.store(true, Ordering::Relaxed)
                                    }
                                }
                                continue;
                            }
                            // On Connection info, a number copies
                            // that line.
                            if let Some(page) = connect.as_mut() {
                                match key.code {
                                    KeyCode::Char('i') | KeyCode::Char('I') | KeyCode::Esc => {
                                        connect = None
                                    }
                                    KeyCode::Char(digit @ '1'..='9') => {
                                        if let Some(line) = page
                                            .lines
                                            .iter()
                                            .chain(&page.templates)
                                            .nth(digit as usize - '1' as usize)
                                        {
                                            page.note = Some(if crate::reach::copy(&line.url) {
                                                format!("Copied {}", line.url)
                                            } else {
                                                "Could not copy; select the line with the mouse."
                                                    .into()
                                            });
                                        }
                                    }
                                    KeyCode::Char('q') => stop.store(true, Ordering::Relaxed),
                                    KeyCode::Char('c')
                                        if key.modifiers.contains(KeyModifiers::CONTROL) =>
                                    {
                                        stop.store(true, Ordering::Relaxed)
                                    }
                                    _ => (),
                                }
                                continue;
                            }
                            // What: the Device panel takes every key, so q
                            // typed there never stops the server; Enter (or
                            // c) on the workers page opens it for the
                            // highlighted row, online or offline, and
                            // Ctrl+C there stops the server instead.
                            // Why: see the selection note above; Ctrl+C on
                            // the workers page opened the controls.
                            // Look here if: a key on the panel reaches the
                            // workers page, or Enter opens the wrong row.
                            if let Some(view) = panel.as_mut() {
                                if view.handle_key(key, &fleet) {
                                    panel = None;
                                }
                                continue;
                            }
                            // Pickaxe's own update, as on the token
                            // dashboards: U downloads it (a restart waits for
                            // the profiles, so it never stops the server), X
                            // hides the notice.
                            if let Some(crate::update::Press::Said(said)) =
                                crate::tui::update_key(key.code, false)
                            {
                                update_said = (!said.is_empty()).then_some(said);
                                continue;
                            }
                            update_said = None;
                            match key.code {
                                _ if super::panel::opens_panel(&key, !advanced && !overview) => {
                                    // `devices` holds this frame's rows in
                                    // the table's order.
                                    let opened = stats.lock().ok().and_then(|stats| {
                                        DevicePanel::for_selection(
                                            &stats.device_stats,
                                            &devices,
                                            &selection,
                                            Instant::now(),
                                        )
                                    });
                                    if let Some(view) = opened {
                                        panel = Some(ready_panel(
                                            view,
                                            bound,
                                            sv1_bound,
                                            authority.as_deref(),
                                            &fleet,
                                        ));
                                    }
                                }
                                KeyCode::Char('a') | KeyCode::Char('A') => {
                                    advanced = !advanced;
                                    donation_shown = false;
                                }
                                KeyCode::Char('d') | KeyCode::Char('D') if advanced => {
                                    donation_shown = !donation_shown;
                                }
                                KeyCode::Char('p') | KeyCode::Char('P') if !advanced => {
                                    if let Some(api) = p2pool_screens_api.as_deref() {
                                        p2pool_screens = crate::p2pool::view::Screens::open(
                                            api,
                                            config.network,
                                            Some(config.payout_address.as_str()),
                                            Some("the dashboard"),
                                        )
                                        .ok();
                                    }
                                }
                                KeyCode::Char('i') | KeyCode::Char('I') if !advanced => {
                                    connect =
                                        Some(connect_page(crate::reach::Interfaces::detect()));
                                }
                                KeyCode::Esc => advanced = false,
                                KeyCode::Tab if !advanced => overview = !overview,
                                // The donation changes only in Advanced
                                // settings, once D has opened it; a step
                                // key there first opens it.
                                KeyCode::Char('+')
                                | KeyCode::Char('=')
                                | KeyCode::Char('-')
                                | KeyCode::Left
                                | KeyCode::Right
                                    if advanced && !donation_shown =>
                                {
                                    donation_shown = true;
                                }
                                KeyCode::Char('+')
                                | KeyCode::Char('=')
                                | KeyCode::Char('-')
                                | KeyCode::Left
                                | KeyCode::Right
                                    if advanced =>
                                {
                                    step_donation(
                                        donation_value,
                                        &mut next_donation,
                                        matches!(
                                            key.code,
                                            KeyCode::Char('+')
                                                | KeyCode::Char('=')
                                                | KeyCode::Right
                                        ),
                                        config_path,
                                        profile,
                                        &mut setting_error,
                                    );
                                }
                                KeyCode::Char('q') => stop.store(true, Ordering::Relaxed),
                                KeyCode::Char('c')
                                    if key.modifiers.contains(KeyModifiers::CONTROL) =>
                                {
                                    stop.store(true, Ordering::Relaxed)
                                }
                                KeyCode::Up if overview => {
                                    device_offset = device_offset.saturating_sub(1)
                                }
                                KeyCode::Down if overview => {
                                    device_offset = device_offset.saturating_add(1)
                                }
                                KeyCode::PageUp if overview => {
                                    device_offset = device_offset.saturating_sub(10)
                                }
                                KeyCode::PageDown if overview => {
                                    device_offset = device_offset.saturating_add(10)
                                }
                                // On the workers page these keys
                                // move the highlight (the overview scrolls).
                                KeyCode::Up
                                | KeyCode::Down
                                | KeyCode::PageUp
                                | KeyCode::PageDown
                                | KeyCode::Home
                                | KeyCode::End
                                    if !advanced && !overview =>
                                {
                                    selection.step(key.code, &labels)
                                }
                                _ => (),
                            }
                        }
                    }
                }
            } else if let Some(view) = view {
                // What the terminal pages show, then the view's requests as
                // their keys apply them.
                let frame = ServerFrame {
                    network: config.network,
                    title: dashboard_title,
                    mode: serve_mode,
                    joining: pool_address.is_some() && !declaring,
                    pool: pool_address.clone(),
                    node_client: node_client.clone(),
                    lights: status_lights(
                        own_p2pool.as_ref(),
                        pool_address.is_some() && !declaring,
                        &snapshot,
                        &devices,
                    ),
                    header: texts.header(&devices, &devices_at),
                    overview: texts.overview(),
                    started: started.clone(),
                    devices_hint: devices_at.clone(),
                    connect: view_connect.clone().unwrap_or_default(),
                    p2pool: p2pool_screens_api.as_ref().map(|api| P2poolNode {
                        api: api.clone(),
                        own: config.payout_address.clone(),
                    }),
                    donation: donation_value,
                    next_donation,
                    setting_error,
                    panel: panel.as_ref().map(|open| PanelFrame {
                        text: open.text(),
                        input: open.input(),
                    }),
                    devices: devices.clone(),
                    // The rows are in `devices`; the device addresses stay
                    // here (see the devices file).
                    stats: ServerStats {
                        device_stats: Default::default(),
                        ..snapshot
                    },
                };
                view.show(frame);
                for control in view.controls() {
                    match control {
                        ServerControl::Stop => stop.store(true, Ordering::Relaxed),
                        ServerControl::Donation { up } => step_donation(
                            donation_value,
                            &mut next_donation,
                            up,
                            config_path,
                            profile,
                            &mut setting_error,
                        ),
                        ServerControl::ReadAddresses => {
                            view_connect = Some(ConnectInfo::from(&connect_page(
                                crate::reach::Interfaces::detect(),
                            )));
                        }
                        // As Enter on a row: `devices` holds the rows shown.
                        ServerControl::OpenDevice(label) => {
                            let opened = stats.lock().ok().and_then(|stats| {
                                DevicePanel::for_label(
                                    &stats.device_stats,
                                    &devices,
                                    &label,
                                    Instant::now(),
                                )
                            });
                            if let Some(opened) = opened {
                                panel = Some(ready_panel(
                                    opened,
                                    bound,
                                    sv1_bound,
                                    authority.as_deref(),
                                    &fleet,
                                ));
                            }
                        }
                        ServerControl::PanelKey(key) => {
                            if panel
                                .as_mut()
                                .is_some_and(|open| open.handle_key(key.into(), &fleet))
                            {
                                panel = None;
                            }
                        }
                        ServerControl::ClosePanel => panel = None,
                    }
                }
                thread::sleep(VIEW_INTERVAL);
            } else {
                if !stdout_kept_for_status() {
                    println!("{status}");
                }
                thread::sleep(Duration::from_secs(1));
            }
        }
        Ok(())
    })();
    stop.store(true, Ordering::Relaxed);
    let _ = reports.join();
    if let Some((_, uplink)) = uplink {
        let _ = uplink.join();
    }
    let firmware_result = firmware
        .map(|worker| {
            worker
                .join()
                .map_err(|_| "SV1 listener stopped unexpectedly".to_owned())
                .and_then(|r| r)
        })
        .unwrap_or(Ok(()));
    let server_result = match worker {
        Some(worker) => worker
            .join()
            .map_err(|_| "mining server stopped unexpectedly")?,
        None => Ok(()),
    };
    let door_result = match door {
        Some(door) => door
            .join()
            .map_err(|_| "mining listener stopped unexpectedly")?,
        None => Ok(()),
    };
    result
        .and(server_result)
        .and(firmware_result)
        .and(door_result)
}

// Flags that go together
// What: fallback pools with --public only for a pool that runs your own
// P2Pool (a Public Solo Endpoint mines your node, whose templates do not
// fail over); with your own P2Pool, the fee only from the coinbase (P2Pool
// pays it in each block) and no Job Declaration from miners (P2Pool builds
// the jobs); the pool name with --upstream only with --job-declaration
// (without it the pool builds the blocks and is told no name); --upstream
// with at least one device port, since the adapter serves devices through
// it and nothing else is bound there.
// Look here if: a Pool-mode command is refused, a Public Solo Endpoint
// takes fallback pools, or an --upstream command has no device port.
fn check_pool_flags(action: &StratumV2Command) -> Result<(), String> {
    let StratumV2Command::Serve {
        own_p2pool,
        service,
        sv1_listen,
        public,
        fallback_pool,
        pool_fee_mode,
        accept_job_declaration,
        upstream,
        job_declaration,
        pool_tag,
        listen,
        ..
    } = action
    else {
        return Ok(());
    };
    if !upstream.is_empty() && listen.is_none() && sv1_listen.is_none() {
        return Err(
            "--upstream needs --listen (SV2 devices) or --sv1-listen (SV1 devices): \
             neither was given"
                .into(),
        );
    }
    // The service takes its ports from the saved ASIC setup.
    if *own_p2pool && sv1_listen.is_none() && !service {
        return Err(
            "--own-p2pool needs --sv1-listen, where SV1 devices connect (such as \
             0.0.0.0:3333)"
                .into(),
        );
    }
    if pool_tag.is_some() && !upstream.is_empty() && job_declaration.is_none() {
        return Err(
            "--pool-tag with --upstream needs --job-declaration: without it the pool builds \
             the blocks"
                .into(),
        );
    }
    if *public && !own_p2pool && !fallback_pool.is_empty() {
        return Err(
            "--fallback-pool with --public needs --own-p2pool: a Public Solo Endpoint mines \
             your own node"
                .into(),
        );
    }
    if *own_p2pool
        && matches!(
            pool_fee_mode,
            Some(crate::donation::bch::FeeMode::Work | crate::donation::bch::FeeMode::Both)
        )
    {
        return Err(
            "with --own-p2pool, P2Pool pays the fee in the coinbase of each block: use \
             --pool-fee-mode coinbase (work and both mine the fee as work, which P2Pool \
             cannot)"
                .into(),
        );
    }
    if *own_p2pool && accept_job_declaration.is_some() {
        return Err(
            "--accept-job-declaration is not taken with --own-p2pool: P2Pool builds the jobs"
                .into(),
        );
    }
    Ok(())
}

/// What `--own-p2pool`'s flags set in P2Pool: with
/// --public the operator's fee (`--pool-fee`, `--pool-fee-address`, by
/// default the payout address), in any mode the pool signature
/// (`--pool-tag`), and from `config.p2pool` (a profile's, or
/// `--p2pool-donation`, `--p2pool-standalone`, `--node-p2p`) P2Pool's own
/// donation (1% by default), standalone or linked, and the node's P2P
/// port. `None` without `--own-p2pool`.
fn own_options(
    action: &StratumV2Command,
    config: &RuntimeConfig,
) -> Result<Option<crate::p2pool::own::Options>, String> {
    let StratumV2Command::Serve {
        own_p2pool: true,
        public,
        pool_fee,
        pool_fee_address,
        pool_tag,
        ..
    } = action
    else {
        return Ok(None);
    };
    let config::SavedP2Pool {
        donation,
        standalone,
        node_p2p,
    } = &config.p2pool;
    use crate::p2pool::launch::{Operator, DEFAULT_DONATION_BPS};
    let fee = match pool_fee.filter(|rate| *public && u16::from(*rate) > 0) {
        Some(rate) => Some((
            u16::from(rate),
            config::validate_coinbase_address(
                config.network,
                pool_fee_address
                    .as_deref()
                    .unwrap_or(config.payout_address.as_str()),
            )
            .map_err(|_| "the pool fee address must be a q or p address on this network")?,
        )),
        None => None,
    };
    let operator = Operator {
        fee,
        signature: pool_tag
            .as_deref()
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(str::to_owned),
        donation: donation.map_or(DEFAULT_DONATION_BPS, u16::from),
    };
    operator.validate()?;
    Ok(Some(crate::p2pool::own::Options {
        operator: Some(operator),
        standalone: *standalone,
        node_p2p: node_p2p
            .as_deref()
            .map(config::validate_node_p2p)
            .transpose()?,
    }))
}

// What: when the device's identity names a share address (`,p2p=`, as a
// BCH P2Pool node with no share address of its own requires), the donation
// channel names the donation key's own share address the same way; refused
// (a node with a share address of its own refuses another), it asks once
// more under the bare donation address.
// Why: such a node refused the bare donation address, which dropped the
// donation at every P2Pool pool of that kind. P2Pool's own block donation
// is the pool's and separate from Pickaxe's.
// Look here if: the donation channel is refused at a P2Pool node.
fn p2pool_jd_identity(
    network: crate::config::MiningNetwork,
    identity: &str,
) -> Result<String, String> {
    let (payout, supplied_share) = match identity.split_once(",p2p=") {
        Some((payout, share)) => (payout, Some(share)),
        None => (identity, None),
    };
    let payout = crate::config::validate_payout_address(network, payout)
        .map_err(|_| "P2Pool own templates need a payout CashAddr on the selected network")?;
    let share = match supplied_share {
        Some(share) if !share.is_empty() && !share.contains([',', ' ']) => share.to_owned(),
        Some(_) => return Err("invalid P2Pool share-owner identity".into()),
        None => crate::tx::p2pool_share_address(&payout)?,
    };
    Ok(format!("{payout},p2p={share}"))
}

fn donation_route(
    network: crate::config::MiningNetwork,
    identity: &str,
    rate: Arc<RwLock<crate::donation::bch::BchDonation>>,
) -> super::sv1::DonationRoute {
    let address = crate::donation::bch::address(network).to_owned();
    let names_share = identity
        .split_once([',', ' '])
        .is_some_and(|(_, options)| options.contains("p2p="));
    match names_share
        .then(|| crate::tx::p2pool_share_address(&address).ok())
        .flatten()
    {
        Some(share) => super::sv1::DonationRoute {
            identity: format!("{address},p2p={share}"),
            rate,
            fallback: Some(address),
        },
        None => super::sv1::DonationRoute {
            identity: address,
            rate,
            fallback: None,
        },
    }
}

/// The pool's second node from `--jd-verify-node`:
/// stratum2+tcp://HOST:PORT/KEY, the key in the address as a pool's.
fn verify_node(address: &str) -> Result<super::jd::verify::VerifyNode, String> {
    let (address, key) =
        super::split_pool_address(address).map_err(|error| format!("--jd-verify-node: {error}"))?;
    let key = key.ok_or(
        "--jd-verify-node needs the node's key in its address: stratum2+tcp://HOST:PORT/KEY",
    )?;
    let authority = authority_key(&key)
        .map_err(|_| "--jd-verify-node's key is not an SV2 authority public key")?;
    Ok(super::jd::verify::VerifyNode { address, authority })
}

/// The remote SV2 pools from `--upstream`, `--upstream-key` and
/// `--upstream-user`, in failover order: one key per pool, in the same order.
/// A key is the pool's authority public key as SV2 pools publish it:
/// Base58Check of version 1 and the 32-byte x-only key, the form this server
/// prints for its own. The identity, shared by all the pools, defaults to the
/// payout address, which solo SV2 pools pay; it is never printed.
fn pool_upstreams(
    config: &RuntimeConfig,
    addresses: &[String],
    keys: &[String],
    user: Option<&str>,
    start_difficulty: Option<u64>,
) -> Result<Vec<super::sv1::Upstream>, String> {
    if !keys.is_empty() && keys.len() != addresses.len() {
        return Err(
            "give one --upstream-key for each --upstream, in the same order, or put each key \
             in its address (stratum2+tcp://HOST:PORT/KEY)"
                .into(),
        );
    }
    let identity = match user.map(str::trim) {
        Some(user) => {
            if user.is_empty() || user.len() > 255 || user.chars().any(char::is_control) {
                return Err("--upstream-user must be 1 to 255 printable characters".into());
            }
            super::coinbase_limit::named(user)
                .map_err(|error| format!("--upstream-user: {error}"))?;
            user.to_owned()
        }
        None => {
            config::validate_payout_address(config.network, &config.payout_address).map_err(
                |_| "--upstream-user, or a valid payout address for the selected network, is required",
            )?;
            config.payout_address.clone()
        }
    };
    addresses
        .iter()
        .enumerate()
        .map(|(index, address)| {
            // The key may come in the address, as pools publish
            // it; given in both places, the two must agree.
            let (address, embedded) = super::split_pool_address(address)
                .map_err(|error| format!("--upstream: {error}"))?;
            let key = match (keys.get(index).map(|key| key.trim()), embedded) {
                (Some(given), Some(embedded)) if given != embedded => {
                    return Err("--upstream-key differs from the key in --upstream".into())
                }
                (Some(given), _) => given.to_owned(),
                (None, Some(embedded)) => embedded,
                (None, None) => {
                    return Err(
                        "give the pool's key with --upstream-key, or in its address as \
                                stratum2+tcp://HOST:PORT/KEY"
                            .into(),
                    )
                }
            };
            let authority = authority_key(&key)
                .map_err(|_| "--upstream-key is not an SV2 authority public key")?;
            Ok(super::sv1::Upstream {
                address,
                authority,
                identity: identity.clone(),
                remote: true,
                donation: None,
                public: false,
                prefer: None,
                fixed_version: false,
                miners: None,
                serving: None,
                primary: None,
                start_difficulty,
                devices: None,
            })
        })
        .collect()
}

/// The first of two or more --upstream pools is the one devices at the later
/// ones come back to (`sv1::watch_primary`); one pool prefers none.
fn prefer_first_upstream(pools: &mut [super::sv1::Upstream]) {
    let [first, rest @ ..] = pools else {
        return;
    };
    if rest.is_empty() {
        return;
    }
    let primary = Arc::new(super::sv1::Preferred::default());
    first.primary = Some(primary.clone());
    for pool in rest {
        pool.prefer = Some(primary.clone());
    }
}

/// A pool's SV2 authority key from its published base58 form.
fn authority_key(key: &str) -> Result<[u8; 32], ()> {
    let decoded = stratum_core::bitcoin::base58::decode_check(key).map_err(|_| ())?;
    match decoded.as_slice() {
        [1, 0, key @ ..] => key.try_into().map_err(|_| ()),
        _ => Err(()),
    }
}

/// Solo mining's fallback pools, each with its key in its
/// address; devices open their channels there with the payout address.
fn fallback_upstreams(
    config: &RuntimeConfig,
    addresses: &[String],
) -> Result<Vec<super::sv1::Upstream>, String> {
    config::validate_payout_address(config.network, &config.payout_address)
        .map_err(|_| "--fallback-pool needs a valid payout address for the selected network")?;
    addresses
        .iter()
        .map(|address| {
            let (address, key) = super::split_pool_address(address)
                .map_err(|error| format!("--fallback-pool: {error}"))?;
            let key =
                key.ok_or("give each --fallback-pool with its key: stratum2+tcp://HOST:PORT/KEY")?;
            Ok(super::sv1::Upstream {
                address,
                authority: authority_key(&key)
                    .map_err(|_| "a --fallback-pool key is not an SV2 authority public key")?,
                identity: config.payout_address.clone(),
                remote: true,
                donation: None,
                public: false,
                prefer: None,
                fixed_version: false,
                miners: None,
                serving: None,
                primary: None,
                // Solo mining's fallbacks are pools of last resort while
                // the node is away: they keep the pool's own first
                // difficulty, as they did before the start difficulty
                // could be given.
                start_difficulty: None,
                devices: None,
            })
        })
        .collect()
}

fn save_donation(path: &Path, profile: Option<&str>, value: BchDonation) -> Result<(), ()> {
    // Preserve unrelated saved settings. Saving must succeed before new jobs
    // use the changed percentage; in-flight jobs retain their original policy.
    let mut saved = config::SavedConfig::load_optional(path)
        .map_err(|_| ())?
        .unwrap_or_default();
    saved.bch_donation_bps = Some(value);
    saved.save(path).map_err(|_| ())?;
    // What: a server started from a setup profile saves the donation into
    // that profile too.
    // Why: starting from a profile takes the profile's settings, so a change
    // made here was lost at the next start.
    // Look here if: a donation changed on the server's Advanced page comes
    // back changed after a restart from a profile.
    if let Some(name) = profile {
        let profiles_path = config::profiles_path(path);
        let mut profiles = config::MiningProfiles::load_optional(&profiles_path).map_err(|_| ())?;
        let entry = profiles
            .profiles
            .iter_mut()
            .find(|entry| entry.name.eq_ignore_ascii_case(name))
            .ok_or(())?;
        entry.settings.bch_donation_bps = Some(value);
        profiles.save(&profiles_path).map_err(|_| ())?;
    }
    Ok(())
}

/// The Advanced page's donation change, from its keys or a view: one 0.5%
/// step from the donation chosen for the next start (else the running one),
/// saved at once. A save that fails keeps the old choice and says so in
/// `setting_error`.
// What: the running server keeps the donation it started with; a change is
// saved and mines from the next start.
// Why: the owner's rule (2026-12-12): a donation change takes a restart.
// Look here if: a donation change reaches the running server's jobs, or is
// lost at the next start.
fn step_donation(
    running: BchDonation,
    next: &mut Option<BchDonation>,
    up: bool,
    config_path: &Path,
    profile: Option<&str>,
    setting_error: &mut Option<&'static str>,
) {
    let current = next.unwrap_or(running);
    let stepped = current.adjusted(up).at_least_minimum();
    if stepped != current {
        match save_donation(config_path, profile, stepped) {
            Ok(()) => {
                *next = (stepped != running).then_some(stepped);
                *setting_error = None;
            }
            Err(()) => *setting_error = Some("Could not save donation; previous setting retained"),
        }
    }
}

/// How often a view gets a frame and its requests are applied.
const VIEW_INTERVAL: Duration = Duration::from_millis(200);

/// A Device panel opened from the workers page or a view: told where
/// devices reach this server (for its pool pages), and asking
/// the device what it is.
fn ready_panel(
    mut panel: DevicePanel,
    sv2: Option<std::net::SocketAddr>,
    sv1: Option<std::net::SocketAddr>,
    authority: Option<&str>,
    fleet: &Arc<Fleet>,
) -> DevicePanel {
    panel.set_server_urls(
        connect_lines(sv2, sv1, authority, crate::reach::Interfaces::detect())
            .into_iter()
            .map(|line| (line.place, line.sv2, line.url))
            .collect(),
    );
    panel.identify(fleet);
    panel
}

/// What the server started with.
struct Started {
    sv2: Option<std::net::SocketAddr>,
    sv1: Option<std::net::SocketAddr>,
    /// Where templates are served, if they are.
    templates: Option<std::net::SocketAddr>,
    start_difficulty: u64,
    /// The configured start difficulty when joining a pool (`pools` is
    /// `Some`): devices there take their first difficulty from the pool,
    /// set by the rate this server declares. `None` when unconfigured.
    join_start_difficulty: Option<u64>,
    pool_tag: String,
    /// The pools in failover order, when joining.
    pools: Option<String>,
    /// The pool knows this server by another name than the payout address.
    custom_user: bool,
    /// A public pool's fee, and whether it goes to the payout address.
    fee: Option<(crate::donation::bch::PoolFee, bool)>,
    /// The Job Declaration modes the pool accepts, if any.
    job_declaration: Option<super::jd::AcceptJd>,
    /// Solo mining's fallback pools, in order.
    fallbacks: Option<String>,
    /// How this server declares its node's templates to the
    /// first pool, when it does.
    declaring: Option<crate::cli::JobDeclarationMode>,
    /// The ASIC-exclusive token mined instead of BCH, its
    /// donation and that donation's default.
    token: Option<(
        &'static str,
        crate::donation::TokenDonation,
        crate::donation::TokenDonation,
    )>,
    /// A launcher's host fee: paid in BCH solo, else not used.
    host: Option<crate::donation::host::HostShown>,
}

/// Thousands separators in a difficulty for the start lines: 200,000.
fn grouped(difficulty: u64) -> String {
    let digits = difficulty.to_string();
    let mut grouped = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            grouped.push(',');
        }
        grouped.push(digit);
    }
    grouped
}

/// What: the server's start values for its Advanced page: listening
/// addresses, the start difficulty and the vardiff rule, the pool's name, a
/// public pool's fee, the pools joined and a launcher's host fee. It never
/// shows an address or key but the host fee's, which the launcher chose: the
/// pool fee says "your payout address" or "another address".
/// Why: these are set in the setup or on the command line, and apply after a
/// restart; the operator could not see them on a running server.
/// Look here if: the Advanced page shows a wrong start value or an address.
fn started_text(started: &Started) -> String {
    let mut text =
        String::from("Set at start (change in setup or on the command line · restart to apply):\n");
    let listen = |name: &str, address: Option<std::net::SocketAddr>| {
        address.map(|address| format!("{name} {address}"))
    };
    let listeners: Vec<String> = [
        listen("SV2", started.sv2),
        listen("SV1", started.sv1),
        listen("Templates", started.templates),
    ]
    .into_iter()
    .flatten()
    .collect();
    if !listeners.is_empty() {
        text.push_str(&format!("Listening  {}\n", listeners.join(" · ")));
    }
    match &started.pools {
        Some(pools) => {
            text.push_str(&format!(
                "Pools  {pools} (in failover order), username: {}\n",
                if started.custom_user {
                    "your own"
                } else {
                    "your payout address"
                }
            ));
            // The pool sets each device's first difficulty from the
            // hashrate this server declares for it: the start difficulty
            // when one is configured, else the pool's own default.
            if let Some(difficulty) = started.join_start_difficulty {
                text.push_str(&format!(
                    "Start difficulty  {}; the pool then moves each device toward 20 shares a \
                     minute\n",
                    grouped(difficulty)
                ));
            }
        }
        None => {
            text.push_str(&format!(
                "Start difficulty  {}; vardiff then moves each device toward 20 shares a \
                 minute\n",
                grouped(started.start_difficulty)
            ));
        }
    }
    if let Some(fallbacks) = &started.fallbacks {
        text.push_str(&format!(
            "Fallback pools  {fallbacks} (in order), while your node gives no work; devices \
             come back 30 seconds after it answers again\n"
        ));
    }
    if let Some((token, donation, default)) = started.token {
        text.push_str(&format!(
            "Token  {token} instead of BCH; its donation is {donation} of the mining work \
             (default {default}, can be 0%), set in the setup or with --token-donation. The \
             BCH donation above applies to BCH mining only.\n"
        ));
    }
    if let Some(mode) = started.declaring {
        let mode = match mode {
            crate::cli::JobDeclarationMode::Full => "Full-Template",
            crate::cli::JobDeclarationMode::Coinbase => "Coinbase-only",
            crate::cli::JobDeclarationMode::FullRequired => {
                "Full-Template required (no pool-template fallback)"
            }
            crate::cli::JobDeclarationMode::CoinbaseRequired => {
                "Coinbase-only required (no pool-template fallback)"
            }
        };
        text.push_str(&format!(
            "Your templates  {mode} Job Declaration at the first pool, from your node; devices \
             mine the pools' own jobs while it refuses them\n"
        ));
    }
    if !started.pool_tag.is_empty() {
        text.push_str(&format!("Pool name  {}\n", started.pool_tag));
    }
    if let Some((fee, to_payout)) = &started.fee {
        text.push_str(&format!(
            "Pool fee  {} from {}, to {}\n",
            fee.rate,
            fee.mode,
            if *to_payout {
                "your payout address"
            } else {
                "another address"
            }
        ));
    }
    if let Some(host) = &started.host {
        text.push_str(&format!("Host fee  {host}\n"));
    }
    if let Some(accept) = started.job_declaration {
        let modes = match accept {
            super::jd::AcceptJd::CoinbaseOnly => "Coinbase-only",
            super::jd::AcceptJd::FullTemplate => "Full-Template",
            super::jd::AcceptJd::Both => "Full-Template and Coinbase-only",
        };
        text.push_str(&format!(
            "Miners' own templates  {modes} Job Declaration on the SV2 port; their coinbase \
             pays your fee and the donation in full\n"
        ));
    }
    text
}

/// The donation as the dashboard shows it, with its two parts; (####
/// merge-mining v2) merge-mined tokens split the same way, the reward part
/// from each win.
fn donation_summary(donation: BchDonation) -> String {
    let (work, reward) = donation.shares();
    format!("{donation} ({work} of work · {reward} of block rewards and token wins)")
}

/// Advanced settings: the donation, in 0.5% steps.
/// The donation and its validated-work line are `None` until D opens them.
fn render_advanced(
    frame: &mut Frame<'_>,
    donation: Option<(BchDonation, Option<BchDonation>)>,
    error: Option<&str>,
    started: &str,
) {
    let mut text = match donation {
        Some((donation, next)) => format!(
            "{started}\n▾ Donation  {}\n\n←/→ or +/-  Change donation · d  Close · a or Esc  Back",
            crate::donation::donation_label(donation, next),
        ),
        None => format!("{started}\n▸ Donation  d\n\na or Esc  Back"),
    };
    if let Some(error) = error {
        text.push_str(&format!("\n\n{error}"));
    }
    frame.render_widget(
        Paragraph::new(text)
            .block(crate::tui::with_update_notice(
                Block::bordered().title("Pickaxe · Advanced settings"),
            ))
            .wrap(Wrap { trim: false }),
        frame.area(),
    );
}

/// What: the colored lights over both dashboard pages, as on the P2Pool
/// screen: P2Pool's and your BCH node's when the server runs your own
/// P2Pool node, the pool's when it joins one, and the node's when it builds
/// its own templates (solo, or Job Declaration with the pool's light too).
/// Why: whether the pool and node work was a line of text among many.
/// Look here if: a light's color disagrees with its text.
type StatusLight = (&'static str, Light, String);

/// What: the API whose P2Pool screens `p` opens: your own P2Pool node's; a joined
/// node's as --p2pool-api names it, else the --p2pool-prepare-api node's,
/// else port 46884 on the pool's host when the login names a share address
/// (`,p2p=`, as the ASIC setup's Join P2Pool sends). `None` when the server
/// neither runs nor joins P2Pool, and the dashboards then offer no `p`.
/// Look here if: `p` opens another node than the one mined at, or none at
/// a P2Pool node.
fn p2pool_screens_api(
    own: bool,
    api: Option<&str>,
    prepare: Option<&str>,
    pool: Option<&super::sv1::Upstream>,
) -> Result<Option<String>, String> {
    use crate::p2pool::view;
    if own {
        return Ok(Some(view::own_api()));
    }
    if let Some(api) = api {
        return view::api_base(api).map(Some);
    }
    let Some(pool) = pool else {
        return Ok(None);
    };
    if let Some(base) = prepare.and_then(|url| {
        url.trim()
            .trim_end_matches('/')
            .strip_suffix("/jd_prepare")
            .and_then(|base| view::api_base(base).ok())
    }) {
        return Ok(Some(base));
    }
    let names_share = pool
        .identity
        .split_once([',', ' '])
        .is_some_and(|(_, options)| options.contains("p2p="));
    Ok(names_share
        .then(|| view::joined_api(&pool.address))
        .flatten())
}

fn status_lights(
    own: Option<&crate::p2pool::own::OwnNode>,
    joining: bool,
    stats: &ServerStats,
    devices: &[DeviceSnapshot],
) -> Vec<StatusLight> {
    if let Some(own) = own {
        return own.lights();
    }
    if joining {
        let (light, text) = pool_light(devices);
        return vec![("Pool", light, text)];
    }
    let mut lights = Vec::new();
    // An ASIC-exclusive token needs no node.
    if stats.template_source != Some(super::provider::SourceKind::Token) {
        let (light, text) = match (stats.template_ready, stats.last_template_error) {
            (true, _) => (
                Light::Green,
                stats
                    .height
                    .map(|height| format!("templates ready · height {height}"))
                    .unwrap_or_else(|| "templates ready".into()),
            ),
            (false, Some(error)) => (Light::Red, error.to_owned()),
            (false, None) => (Light::Yellow, "waiting for the first template".into()),
        };
        lights.push(("Node", light, text));
    }
    if let Some(jd) = &stats.jd_client {
        let light = match jd.state {
            "active" => Light::Green,
            "connecting" => Light::Yellow,
            _ => Light::Red,
        };
        lights.push(("Pool", light, format!("Job Declaration {}", jd.state)));
    }
    lights
}

/// The pool's light when the server joins one: green while a worker mines
/// through it, red when the last connection failed at the pool.
fn pool_light(devices: &[DeviceSnapshot]) -> (Light, String) {
    let online = devices.iter().filter(|device| device.connected).count();
    if online > 0 {
        return (
            Light::Green,
            format!("connected · {online} of {} workers", devices.len()),
        );
    }
    let refused = devices
        .iter()
        .filter_map(|device| device.adapter_error.or(device.connection_error))
        .find(|error| error.starts_with("upstream"));
    match refused {
        Some(error) => (Light::Red, error.to_owned()),
        None if devices.is_empty() => (Light::Grey, "connects when a worker does".into()),
        None => (Light::Yellow, "no worker connected".into()),
    }
}

/// The lights as one line, or one line each when they do not fit in
/// `width` columns together, so they never push the page's own text out.
fn light_lines(lights: &[StatusLight], width: u16) -> Vec<ratatui::text::Line<'static>> {
    use ratatui::text::{Line, Span};
    let spans = |(name, light, detail): &StatusLight| {
        vec![
            Span::raw(format!("{name} ")),
            crate::p2pool::screen::light_span(*light),
            Span::raw(format!(" {detail}")),
        ]
    };
    let mut together = Vec::new();
    for (index, light) in lights.iter().enumerate() {
        if index > 0 {
            together.push(Span::raw("   "));
        }
        together.extend(spans(light));
    }
    let together = Line::from(together);
    if lights.is_empty() {
        Vec::new()
    } else if together.width() <= usize::from(width) {
        vec![together]
    } else {
        lights
            .iter()
            .map(|light| Line::from(spans(light)))
            .collect()
    }
}

/// `text` below `lights`.
fn with_lights<'a>(lights: Vec<ratatui::text::Line<'a>>, text: &'a str) -> ratatui::text::Text<'a> {
    let mut lines = lights;
    lines.extend(ratatui::text::Text::from(text).lines);
    ratatui::text::Text::from(lines)
}

/// One tick's overview and workers-page texts, for the terminal pages and
/// a `ServerView` alike.
struct PageText<'a> {
    network: &'a str,
    /// The pools in failover order, or your own P2Pool node by name.
    pools: Option<&'a str>,
    /// This server declares its node's templates to the pool.
    declaring: bool,
    node_client: Option<&'a str>,
    snapshot: &'a ServerStats,
    pool_suffix: &'a str,
    sv2: Option<std::net::SocketAddr>,
    sv1: Option<std::net::SocketAddr>,
    /// Why the last donation change was not saved; shown instead of the
    /// authority key.
    setting_error: Option<&'a str>,
    authority: Option<&'a str>,
}

impl PageText<'_> {
    /// The pool devices mine at, when it builds the blocks.
    fn joined(&self) -> Option<&str> {
        self.pools.filter(|_| !self.declaring)
    }

    /// The overview page's status.
    fn overview(&self) -> String {
        let snapshot = self.snapshot;
        let sv1_bound = self.sv1;
        let bound = self.sv2;
        // A Non-custodial Pool or P2Pool v2 names itself
        // first (the suffix is empty when joining someone's pool).
        if let Some(pool) = self.joined() {
            format!(
                "{}{} · Pool {pool} (SV2, encrypted)\nDevices {} · Sessions {} · Shares {} accepted / {} rejected ({} at SV1 adapter)\nConnection errors: SV1 {}\nSV1 {}",
                self.network,
                self.pool_suffix,
                snapshot.connections,
                snapshot.sessions_started,
                snapshot.shares_accepted,
                snapshot.shares_rejected,
                snapshot.sv1_local_rejected,
                snapshot.sv1_connection_errors,
                sv1_bound.map(|address| address.to_string()).unwrap_or_else(|| "Off".into()),
            )
        } else {
            format!(
            "{} · Node {}{} · Height {}{}\nDevices {} · Sessions {} · Shares {} accepted / {} rejected ({} at SV1 adapter)\nBlocks {} accepted / {} pending / {} rejected · Retries {} · Last {}\nConnection errors: SV2 {} / SV1 {}\nTemplate errors {} · Last {}{}\nSV2 {} · SV1 {}\n{}\n{}{}{}{}",
            self.network, if snapshot.template_ready { "Ready" } else { "Waiting" }, node_label(self.node_client, snapshot),
            snapshot.height.map(|height| height.to_string()).unwrap_or_else(|| "Waiting".into()), self.pool_suffix, snapshot.connections, snapshot.sessions_started,
            snapshot.shares_accepted, snapshot.shares_rejected, snapshot.sv1_local_rejected, snapshot.blocks_accepted, snapshot.blocks_pending,
            snapshot.blocks_rejected, snapshot.block_retries, snapshot.last_block_result.unwrap_or("Waiting"),
            snapshot.connection_errors, snapshot.sv1_connection_errors,
            snapshot.template_failures, snapshot.last_template_error.unwrap_or("None"), notices_suffix(snapshot),
            bound.map(|address| address.to_string()).unwrap_or_else(|| "Off".into()),
            sv1_bound.map(|address| address.to_string()).unwrap_or_else(|| "Off".into()),
            self.setting_error.map(str::to_owned).unwrap_or_else(|| format!("Authority {}", self.authority.unwrap_or("—"))),
            records_line(snapshot),
            templates_line(snapshot),
            jd_line(snapshot),
            jd_client_line(snapshot, self.pools),
            )
        }
    }

    /// The workers page's header, ending with where devices connect.
    fn header(&self, devices: &[DeviceSnapshot], devices_hint: &str) -> String {
        let snapshot = self.snapshot;
        let online = devices.iter().filter(|device| device.connected).count();
        let total_rate: f64 = devices
            .iter()
            .filter(|device| device.connected)
            .filter_map(|device| device.hashrate_estimate)
            .sum();
        if let Some(pool) = self.joined() {
            format!(
                "{}{} · Pool {pool} (SV2, encrypted) · the pool builds blocks and pays\n{online} of {} workers online · {} · Shares {} accepted / {} rejected\n{devices_hint}",
                self.network,
                self.pool_suffix,
                devices.len(),
                crate::telemetry::format_hash_rate(total_rate),
                snapshot.shares_accepted,
                snapshot.shares_rejected,
            )
        } else {
            format!(
                "{} · Node {}{} · Height {}{}\n{online} of {} workers online · {} · Shares {} accepted / {} rejected · Blocks {} accepted / {} pending\n{devices_hint}",
                self.network,
                if snapshot.template_ready { "Ready" } else { "Waiting" },
                node_label(self.node_client, snapshot),
                snapshot.height.map(|height| height.to_string()).unwrap_or_else(|| "Waiting".into()),
                self.pool_suffix,
                devices.len(),
                crate::telemetry::format_hash_rate(total_rate),
                snapshot.shares_accepted,
                snapshot.shares_rejected,
                snapshot.blocks_accepted,
                snapshot.blocks_pending,
            )
        }
    }
}

fn render_dashboard(
    frame: &mut Frame<'_>,
    title: &str,
    status: &str,
    devices: &[DeviceSnapshot],
    offset: usize,
    footer: &str,
    lights: &[StatusLight],
) {
    let lights = light_lines(lights, frame.area().width.saturating_sub(2));
    let areas = Layout::vertical([
        Constraint::Length(10 + lights.len() as u16),
        Constraint::Min(4),
        Constraint::Length(2),
    ])
    .split(frame.area());
    frame.render_widget(
        Paragraph::new(with_lights(lights, status))
            .block(crate::tui::with_update_notice(
                Block::bordered().title(title.to_owned()),
            ))
            .wrap(Wrap { trim: false }),
        areas[0],
    );
    let rows = devices
        .iter()
        .skip(offset)
        .map(|device| Row::new(device_cells(device)));
    let title = format!(
        "Devices · {} sessions · {} onward",
        devices.len(),
        if devices.is_empty() { 0 } else { offset + 1 }
    );
    frame.render_widget(
        Table::new(
            rows,
            [
                Constraint::Length(20),
                Constraint::Length(3),
                Constraint::Length(7),
                Constraint::Length(24),
                Constraint::Length(12),
                Constraint::Length(7),
                Constraint::Length(8),
                Constraint::Length(8),
                Constraint::Min(10),
            ],
        )
        .header(Row::new(DEVICE_COLUMNS).style(Style::default().add_modifier(Modifier::BOLD)))
        .block(Block::bordered().title(title)),
        areas[1],
    );
    frame.render_widget(Paragraph::new(footer), areas[2]);
}

/// The overview's devices table: its columns, and a device's row.
pub const DEVICE_COLUMNS: [&str; 9] = [
    "Device",
    "Via",
    "State",
    "Model",
    "Est. 5m",
    "Power",
    "Accepted",
    "Rejected",
    "Last issue",
];

pub fn device_cells(device: &DeviceSnapshot) -> Vec<String> {
    vec![
        device.label.clone(),
        device.protocol.to_owned(),
        if device.connected {
            "Online"
        } else {
            "Offline"
        }
        .to_owned(),
        device.model.clone().unwrap_or_else(|| "—".into()),
        device
            .hashrate_estimate
            .map(crate::telemetry::format_hash_rate)
            .unwrap_or_else(|| "Measuring".into()),
        power(device.power_w),
        device.accepted.to_string(),
        device.rejected.to_string(),
        device
            .adapter_error
            .or(device.connection_error)
            .or(device.last_rejection)
            .unwrap_or("—")
            .to_owned(),
    ]
}

/// A device's reported power draw: "140 W".
fn power(watts: Option<f64>) -> String {
    watts
        .filter(|watts| watts.is_finite() && *watts > 0.0)
        .map(|watts| format!("{watts:.0} W"))
        .unwrap_or_else(|| "—".into())
}

/// Seconds since the last share, as "12s ago", "4m ago" or "2h ago".
fn ago(seconds: Option<u64>) -> String {
    match seconds {
        None => "—".into(),
        Some(s) if s < 60 => format!("{s}s ago"),
        Some(s) if s < 3600 => format!("{}m ago", s / 60),
        Some(s) => format!("{}h ago", s / 3600),
    }
}

/// A share difficulty in thousands, millions and so on: "4.10K".
pub fn format_difficulty(difficulty: Option<f64>) -> String {
    let Some(mut value) = difficulty.filter(|value| value.is_finite() && *value > 0.0) else {
        return "—".into();
    };
    for unit in ["", "K", "M", "G", "T"] {
        if value < 1000.0 {
            return if unit.is_empty() {
                format!("{value:.0}")
            } else {
                format!("{value:.2}{unit}")
            };
        }
        value /= 1000.0;
    }
    format!("{value:.2}P")
}

/// The workers table, laid out like a pool's worker list; the default page.
/// What: the table scrolls itself to keep the highlighted row (`state`'s
/// selection) in view and shows it reversed; with no selection (the
/// read-only watch view) it scrolls from `state`'s offset.
/// Why: the highlight used to be whichever row was at the scroll position.
/// Look here if: the highlighted row is off screen or not the one Enter
/// opens.
fn render_workers(
    frame: &mut Frame<'_>,
    header: &str,
    devices: &[WorkerLine],
    state: &mut TableState,
    footer: &str,
    lights: &[StatusLight],
) {
    let lights = light_lines(lights, frame.area().width.saturating_sub(2));
    let areas = Layout::vertical([
        Constraint::Length(5 + lights.len() as u16),
        Constraint::Min(4),
        Constraint::Length(2),
    ])
    .split(frame.area());
    frame.render_widget(
        Paragraph::new(with_lights(lights, header))
            .block(crate::tui::with_update_notice(
                Block::bordered().title("Pickaxe · BCH ASIC mining · Workers"),
            ))
            .wrap(Wrap { trim: false }),
        areas[0],
    );
    let rows = devices.iter().map(|device| Row::new(device.cells()));
    let title = match state.selected() {
        Some(index) if index < devices.len() => {
            format!("Workers · {} · row {} selected", devices.len(), index + 1)
        }
        _ => format!(
            "Workers · {} · {} onward",
            devices.len(),
            if devices.is_empty() {
                0
            } else {
                state.offset() + 1
            }
        ),
    };
    frame.render_stateful_widget(
        Table::new(
            rows,
            [
                Constraint::Length(20),
                Constraint::Length(7),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Length(11),
                Constraint::Length(6),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(9),
                Constraint::Length(8),
                Constraint::Length(10),
                Constraint::Length(10),
                Constraint::Length(17),
                Constraint::Length(4),
                Constraint::Min(10),
            ],
        )
        .header(Row::new(WORKER_COLUMNS).style(Style::default().add_modifier(Modifier::BOLD)))
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED))
        .block(Block::bordered().title(title)),
        areas[1],
        state,
    );
    frame.render_widget(Paragraph::new(footer), areas[2]);
}

// Enter opens the Device panel for the highlighted row.
/// The workers page's footer: its keys (with `p` while the server runs or
/// joins P2Pool), then what U last said about Pickaxe's own update in place
/// of the note under them.
fn serve_footer(update_said: Option<&str>, p2pool: bool) -> String {
    let keys = if p2pool {
        SERVE_FOOTER_P2POOL
    } else {
        SERVE_FOOTER
    };
    match update_said {
        Some(said) => format!(
            "{}
{said}",
            keys.lines().next().unwrap_or_default()
        ),
        None => keys.to_owned(),
    }
}

const SERVE_FOOTER: &str ="Tab  Overview · ↑/↓ PgUp/PgDn  Select · Enter  Device panel · i  Connection info · a  Advanced settings · q  Stop server
Now and 1 hour come from validated shares (30s warm-up); Device says, Temp and Fan are the device's own report.";
// `p` opens P2Pool's screens while the server runs or joins P2Pool.
const SERVE_FOOTER_P2POOL: &str = "Tab  Overview · ↑/↓  Select · Enter  Device panel · i  Connection info · p  P2Pool · a  Advanced settings · q  Stop server
Now and 1 hour come from validated shares (30s warm-up); Device says, Temp and Fan are the device's own report.";
const OVERVIEW_FOOTER: &str =
    "Tab  Workers · ↑/↓ PgUp/PgDn  Devices · a  Advanced settings · q  Stop server
Rate uses validated shares; 30s warm-up, up to 5m window.";
const OVERVIEW_FOOTER_P2POOL: &str =
    "Tab  Workers · ↑/↓ PgUp/PgDn  Devices · p  P2Pool · a  Advanced settings · q  Stop server
Rate uses validated shares; 30s warm-up, up to 5m window.";
const WATCH_FOOTER: &str = "↑/↓ PgUp/PgDn  Select · Enter  Device panel · q  Quit (the server keeps running)\nThe server's saved status; Now and 1 hour come from validated shares. Device actions go straight to the device.";

/// One row of the workers table, from the live server or its saved status.
#[derive(Clone, Debug, Default, Deserialize, PartialEq)]
#[serde(default)]
struct WorkerLine {
    label: String,
    protocol: String,
    connected: bool,
    accepted: u64,
    rejected: u64,
    last_rejection: Option<String>,
    hashrate_estimate: Option<f64>,
    hashrate_hour: Option<f64>,
    difficulty: Option<f64>,
    last_share_seconds: Option<u64>,
    connection_error: Option<String>,
    adapter_error: Option<String>,
    reported_hashrate: Option<f64>,
    temperature_c: Option<f64>,
    fan: Option<String>,
    model: Option<String>,
    firmware: Option<String>,
    power_w: Option<f64>,
    /// A public pool miner's effective
    /// donation and their own Pickaxe's credit.
    donation_bps: Option<u16>,
    own_donation_bps: Option<u16>,
}

impl From<&DeviceSnapshot> for WorkerLine {
    fn from(device: &DeviceSnapshot) -> Self {
        Self {
            label: device.label.clone(),
            protocol: device.protocol.to_owned(),
            connected: device.connected,
            accepted: device.accepted,
            rejected: device.rejected,
            last_rejection: device.last_rejection.map(str::to_owned),
            hashrate_estimate: device.hashrate_estimate,
            hashrate_hour: device.hashrate_hour,
            difficulty: device.difficulty,
            last_share_seconds: device.last_share_seconds,
            connection_error: device.connection_error.map(str::to_owned),
            adapter_error: device.adapter_error.map(str::to_owned),
            reported_hashrate: device.reported_hashrate,
            temperature_c: device.temperature_c,
            fan: device.fan.clone(),
            model: device.model.clone(),
            firmware: device.firmware.clone(),
            power_w: device.power_w,
            donation_bps: device.donation_bps,
            own_donation_bps: device.own_donation_bps,
        }
    }
}

/// The workers table's columns.
pub const WORKER_COLUMNS: [&str; 15] = [
    "Worker",
    "Status",
    "Now (5m)",
    "1 hour",
    "Device says",
    "Temp",
    "Fan",
    "Accepted",
    "Rejected",
    "Reject",
    "Last share",
    "Difficulty",
    "Donation",
    "Via",
    "Last issue",
];

/// A worker's row of the workers table, as the terminal shows it.
pub fn worker_cells(device: &DeviceSnapshot) -> Vec<String> {
    WorkerLine::from(device).cells()
}

impl WorkerLine {
    /// The row's cells, under `WORKER_COLUMNS`.
    fn cells(&self) -> Vec<String> {
        let rate = |value: Option<f64>| {
            value
                .map(crate::telemetry::format_hash_rate)
                .unwrap_or_else(|| "Measuring".into())
        };
        let total = self.accepted + self.rejected;
        vec![
            self.label.clone(),
            if self.connected { "Online" } else { "Offline" }.to_owned(),
            rate(self.hashrate_estimate),
            rate(self.hashrate_hour),
            self.reported_hashrate
                .map(crate::telemetry::format_hash_rate)
                .unwrap_or_else(|| "—".into()),
            self.temperature_c
                .map(|temperature| format!("{temperature:.0} °C"))
                .unwrap_or_else(|| "—".into()),
            self.fan.clone().unwrap_or_else(|| "—".into()),
            self.accepted.to_string(),
            self.rejected.to_string(),
            if total == 0 {
                "—".to_owned()
            } else {
                format!("{:.2}%", self.rejected as f64 * 100.0 / total as f64)
            },
            ago(self.last_share_seconds),
            format_difficulty(self.difficulty),
            // The miner's effective
            // donation and their own Pickaxe's credit, never an address.
            super::telemetry::donation_text(self.donation_bps, self.own_donation_bps)
                .unwrap_or_else(|| "—".into()),
            self.protocol.clone(),
            self.adapter_error
                .as_deref()
                .or(self.connection_error.as_deref())
                .or(self.last_rejection.as_deref())
                .unwrap_or("—")
                .to_owned(),
        ]
    }
}

/// Where devices connect, with wildcard listeners shown at this computer's
/// address on the local network; Connection info (`i`) has every address.
fn device_hint(
    sv2: Option<std::net::SocketAddr>,
    sv1: Option<std::net::SocketAddr>,
    interfaces: crate::reach::Interfaces,
) -> String {
    let addresses = device_addresses(sv2, sv1, interfaces);
    if addresses.is_empty() {
        addresses
    } else {
        format!("{addresses} · i  Connection info")
    }
}

/// `device_hint` without the terminal's key for Connection info.
fn device_addresses(
    sv2: Option<std::net::SocketAddr>,
    sv1: Option<std::net::SocketAddr>,
    interfaces: crate::reach::Interfaces,
) -> String {
    let shown = |address: std::net::SocketAddr| {
        crate::reach::addresses(address, interfaces)
            .into_iter()
            .next()
            .map_or(address, |(_, shown)| shown)
    };
    match (sv1, sv2) {
        (Some(sv1), Some(sv2)) => format!(
            "Point devices at: SV1 stratum+tcp://{} · SV2 {}",
            shown(sv1),
            shown(sv2)
        ),
        (Some(sv1), None) => format!("Point devices at: SV1 stratum+tcp://{}", shown(sv1)),
        (None, Some(sv2)) => format!("Point devices at: SV2 {}", shown(sv2)),
        (None, None) => String::new(),
    }
}

/// What this server is, for what a device's username means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServeMode {
    /// Blocks pay this server's payout address.
    Solo,
    /// Each miner's username is their payout address.
    Public,
    /// Devices mine at a remote pool through this computer.
    JoinPool,
    /// A Non-custodial Pool (`standalone`) or P2Pool v2:
    /// each miner mines at your own P2Pool under their own payout.
    P2PoolPool { standalone: bool },
    /// Devices mine this ASIC-exclusive token instead of BCH.
    Token(&'static str),
}

/// One address devices connect to: where it works from and the line to
/// paste into a device (or, for SV2, into another Pickaxe's Join a pool).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectLine {
    pub place: crate::reach::Place,
    pub sv2: bool,
    pub url: String,
}

/// The Connection info page (`i`), like ASICseer's: every address devices
/// connect to, numbered for copying, and what to put as the username.
struct ConnectPage {
    lines: Vec<ConnectLine>,
    /// Where pools take this node's templates, numbered after
    /// `lines`, and the key they pin.
    templates: Vec<ConnectLine>,
    key: Option<String>,
    mode: ServeMode,
    /// Job Declaration is on: joining, this server declares its
    /// node's templates to the pool; a public pool accepts miners' own.
    job_declaration: bool,
    /// The last copy's result.
    note: Option<String>,
}

/// The addresses devices use: SV1 first, as most firmware speaks only SV1,
/// then SV2 with the authority key in the address, the form ckpool and
/// Braiins publish (stratum2+tcp://HOST:PORT/KEY). Each listener appears at
/// every address this computer is reached at (local network, Tailscale).
fn connect_lines(
    sv2: Option<std::net::SocketAddr>,
    sv1: Option<std::net::SocketAddr>,
    authority: Option<&str>,
    interfaces: crate::reach::Interfaces,
) -> Vec<ConnectLine> {
    let mut lines = Vec::new();
    for (listen, sv2) in [(sv1, false), (sv2, true)] {
        let Some(listen) = listen else {
            continue;
        };
        for (place, address) in crate::reach::addresses(listen, interfaces) {
            let url = match (sv2, authority) {
                (false, _) => format!("stratum+tcp://{address}"),
                (true, Some(key)) => format!("stratum2+tcp://{address}/{key}"),
                (true, None) => format!("stratum2+tcp://{address}"),
            };
            lines.push(ConnectLine { place, sv2, url });
        }
    }
    lines
}

/// Where Template Distribution clients (SV2 pools, P2Pool)
/// reach this node's templates, at every address this computer is reached
/// at, as `HOST:PORT`.
fn template_lines(
    listen: Option<std::net::SocketAddr>,
    interfaces: crate::reach::Interfaces,
) -> Vec<ConnectLine> {
    listen
        .map(|listen| {
            crate::reach::addresses(listen, interfaces)
                .into_iter()
                .map(|(place, address)| ConnectLine {
                    place,
                    sv2: true,
                    url: address.to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The addresses in the JSON start line; never a payout.
fn connect_json(lines: &[ConnectLine]) -> serde_json::Value {
    lines
        .iter()
        .map(|line| {
            serde_json::json!({
                "place": line.place.label(),
                "protocol": if line.sv2 { "SV2" } else { "SV1" },
                "url": line.url,
            })
        })
        .collect()
}

/// The Connection info page's heading over its SV1 or SV2 lines.
pub fn connect_heading(sv2: bool) -> &'static str {
    if sv2 {
        "SV2 firmware (Braiins OS, Bitaxe), or another Pickaxe's Join a pool"
    } else {
        "Most ASICs speak SV1 (stock Antminer, Avalon and Whatsminer firmware)"
    }
}

/// The Connection info page's heading over its template lines.
pub const TEMPLATES_HEADING: &str =
    "SV2 pools and P2Pool take this node's templates here (SV2 Template Distribution, with the \
     same key)";

/// The Connection info page's line when no listener is open.
pub const NO_LISTENER: &str = "No listener is open.";

/// The Connection info page's text.
fn connect_text(page: &ConnectPage) -> String {
    let mut text = String::from("How devices connect\n");
    let mut group = None;
    for (index, line) in page.lines.iter().enumerate() {
        if group != Some(line.sv2) {
            group = Some(line.sv2);
            text.push_str(&format!("\n{}:\n", connect_heading(line.sv2)));
        }
        text.push_str(&format!(
            "  {}  {:<14} {}\n",
            index + 1,
            line.place.label(),
            line.url
        ));
    }
    if page.lines.is_empty() {
        text.push_str(&format!("\n{NO_LISTENER}\n"));
    }
    text.push_str(&connect_notes(page));
    // Where pools take this node's templates.
    if !page.templates.is_empty() {
        text.push_str(&format!("\n{TEMPLATES_HEADING}:\n"));
        for (index, line) in page.templates.iter().enumerate() {
            text.push_str(&format!(
                "  {}  {:<14} {}\n",
                page.lines.len() + index + 1,
                line.place.label(),
                line.url
            ));
        }
        if let Some(config) = template_config(page) {
            text.push_str("An SRI pool or Job Declaration client takes them with:\n");
            for line in config.lines() {
                text.push_str(&format!("  {line}\n"));
            }
        }
    }
    text.push_str(&format!(
        "\n{}  Copy a line · i or Esc  Back · q  Stop server",
        match page.lines.len() + page.templates.len() {
            0 | 1 => "1".to_owned(),
            count => format!("1-{count}"),
        }
    ));
    if let Some(note) = &page.note {
        text.push_str(&format!("\n\n{note}"));
    }
    text
}

/// What an SRI pool or Job Declaration client puts in its
/// config to take this node's templates, once they are served.
fn template_config(page: &ConnectPage) -> Option<String> {
    let (Some(first), Some(key)) = (page.templates.first(), page.key.as_deref()) else {
        return None;
    };
    Some(format!(
        "[template_provider_type.Sv2Tp]\naddress = \"{}\"\npublic_key = \"{key}\"\n",
        first.url
    ))
}

/// The Connection info page's notes after the addresses: what to put as
/// the username and password, and who can reach them.
fn connect_notes(page: &ConnectPage) -> String {
    use crate::reach::Place;
    let mut text = String::new();
    // A token instead of BCH.
    if let ServeMode::Token(token) = page.mode {
        text.push_str(&format!(
            "\nUsername: any name for the device; it names the device on the workers page. \
             Devices here mine {token} instead of BCH, with no BCH node: this computer checks \
             each win and saves it. Claiming wins is not done yet.\n"
        ));
    }
    text.push_str(match page.mode {
        ServeMode::Token(_) => "",
        ServeMode::Solo => {
            "\nUsername: any name for the device; it names the device on the workers page. \
             Every block pays this server's payout address.\n"
        }
        ServeMode::Public => {
            "\nUsername: the miner's own BCH address (q or p; the prefix may be left out), \
             optionally followed by .name; the blocks they find pay it. SV2 devices give it \
             as their user identity. Adding ,donation=<percent> (0 to 100 in 0.5% steps) \
             raises that miner's Pickaxe donation above your setting, never below it; \
             what their own Pickaxe visibly donates is credited.\nMerge-mined tokens: each \
             miner mines \
             a root of their own; its token wins pay them, minus their donation and your fee \
             as each token allows.\n"
        }
        // With Job Declaration, this node builds the blocks.
        ServeMode::JoinPool if page.job_declaration => {
            "\nUsername: any name for the device; it names the device on the workers page. \
             This computer mines at the pool for you with your node's templates (Job \
             Declaration), and the pool's own jobs while the pool refuses them.\nMerge-mined \
             tokens: on while your templates are mined; your node builds the blocks, token \
             wins pay your payout address, and only shares that meet the pool's target go to \
             the pool.\n"
        }
        ServeMode::JoinPool => {
            "\nUsername: any name for the device; it names the device on the workers page. \
             This computer mines at the pool for you.\nMerge-mined tokens are off at a pool: \
             the pool builds the blocks, so this computer cannot add token commitments. Mine \
             solo, or at a pool with Job Declaration, to merge-mine.\n"
        }
        ServeMode::P2PoolPool { .. } => {
            "\nUsername: the miner's own BCH address, a q (P2PKH) address because P2Pool \
             pays shares to a key (the prefix may be left out), optionally followed by \
             .name. P2Pool runs here: every block found pays everyone mining here by their \
             work, minus the Pickaxe donation, P2Pool's donation and your fee. Adding \
             ,donation=<percent> (0 to 100 in 0.5% steps) raises that miner's Pickaxe \
             donation above yours, never lowers it; it is mined as work.\n"
        }
    });
    // Where miners' own templates go.
    if page.mode == ServeMode::Public && page.job_declaration {
        text.push_str(
            "Miners' own templates: a Job Declaration client (another Pickaxe's Join a pool \
             with Your templates on) connects to an SV2 line above, with the same key.\n",
        );
    }
    text.push_str("Password: anything; it is not checked.\n");
    let reachable = page
        .lines
        .iter()
        .any(|line| line.place != Place::ThisComputer);
    if !reachable && !page.lines.is_empty() {
        text.push_str(
            "\nOnly programs on this computer can connect. For devices on your network, \
             listen on every interface (such as --sv1-listen 0.0.0.0:3333).\n",
        );
    } else if !page.lines.iter().any(|line| line.place == Place::Tailscale) {
        text.push_str(
            "\nTailscale puts computers in other places on one private network without \
             opening router ports; once it runs here, this computer's Tailscale address \
             appears above.\n",
        );
    }
    if page.mode != ServeMode::JoinPool {
        text.push_str(
            "ASICs in another place connect to a computer there running Pickaxe with Join a \
             pool, pointed at an SV2 line above; only encrypted SV2 crosses the internet.\n",
        );
    }
    text
}

impl From<&ConnectPage> for ConnectInfo {
    fn from(page: &ConnectPage) -> Self {
        Self {
            lines: page.lines.clone(),
            templates: page.templates.clone(),
            notes: connect_notes(page),
            template_config: template_config(page),
        }
    }
}

fn render_connect(frame: &mut Frame<'_>, page: &ConnectPage) {
    frame.render_widget(
        Paragraph::new(connect_text(page))
            .block(crate::tui::with_update_notice(
                Block::bordered().title("Pickaxe · Connection info"),
            ))
            .wrap(Wrap { trim: false }),
        frame.area(),
    );
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// Where the server saves its status for `stratum-v2 watch`: beside the
/// config, like the authority key and the block journal.
pub(crate) fn status_path(config_path: &Path) -> PathBuf {
    config_path.with_extension("sv2-status.json")
}

/// The status published each second: printed in JSON mode and saved for
/// `stratum-v2 watch`. It never contains payouts or credentials.
/// The Job Declaration client's part of the status file.
fn jd_client_json(jd: &super::jd::client::JdClientSummary) -> serde_json::Value {
    serde_json::json!({
        "state": jd.state,
        "mode": jd.mode,
        "custom_jobs": jd.custom_jobs,
        "refused": jd.refused,
        "forwarded": jd.forwarded,
        "accepted": jd.accepted,
        "rejected": jd.rejected,
        "fallbacks": jd.fallbacks,
        "last_error": jd.last_error,
        "declared": jd.declared,
        "provided": jd.provided,
        "dropped": jd.dropped,
        "pushed": jd.pushed,
    })
}

/// The Job Declaration server's part of the status file; its
/// Full-Template counts while it accepts Full-Template.
fn jd_server_json(jd: &server::JdServerStats) -> serde_json::Value {
    serde_json::json!({
        "clients": jd.clients,
        "tokens": jd.tokens,
        "custom_jobs": jd.custom_jobs,
        "refused": jd.refused,
        "last_refusal": jd.last_refusal,
        "blocks": jd.blocks,
        "full_template": jd.validator.map(|validator| serde_json::json!({
            "validator": validator,
            "declared": jd.declared,
            "missing_rounds": jd.missing_rounds,
            "validations": jd.validations,
            "pushed": jd.pushed,
            "push_unmatched": jd.push_unmatched,
            "blocks": {
                "pending": jd.declared_pending,
                "accepted": jd.declared_accepted,
                "rejected": jd.declared_rejected,
            },
        })),
    })
}

/// The template server's part of the status file, with no
/// address.
fn template_server_json(templates: &server::TemplateServerStats) -> serde_json::Value {
    serde_json::json!({
        "clients": templates.clients,
        "sent": templates.sent,
        "withheld": templates.withheld,
        "solutions": {
            "received": templates.solutions,
            "invalid": templates.invalid,
            "refused_locally": templates.refused_locally,
            "unsaved": templates.unsaved,
        },
        "relayed": {
            "pending": templates.relay_pending,
            "accepted": templates.relay_accepted,
            "rejected": templates.relay_rejected,
        },
        "sent_once": {
            "sent": templates.once_sent,
            "accepted": templates.once_accepted,
        },
    })
}

fn status_json(
    network: &str,
    upstream: Option<&str>,
    node: Option<&str>,
    snapshot: &ServerStats,
    donation: BchDonation,
    devices: &[DeviceSnapshot],
) -> serde_json::Value {
    let mut status = serde_json::json!({
        "network": network,
        // What devices mine: BCH, or an ASIC-exclusive token.
        "mode": if snapshot.header_token.is_some() { "asic-token" } else { "bch" },
        "upstream": upstream,
        "node": node,
        "updated": unix_now(),
        "ready": snapshot.template_ready
            || (upstream.is_some() && snapshot.upstream_sessions > 0),
        "height": snapshot.height,
        "donation": donation.to_string(),
        "donation_summary": donation_summary(donation),
        "devices": snapshot.connections,
        "shares_accepted": snapshot.shares_accepted,
        "shares_rejected": snapshot.shares_rejected,
        // Validated BCH work by its job's payout, in expected
        // hashes, and the donation's and fee's fractions of all of it.
        "blocks_accepted": snapshot.blocks_accepted,
        "blocks_unconfirmed": snapshot.blocks_pending,
        "blocks_pending": snapshot.blocks_pending,
        "blocks_rejected": snapshot.blocks_rejected,
        "block_retries": snapshot.block_retries,
        "last_block_result": snapshot.last_block_result,
        "connection_errors": snapshot.connection_errors,
        "sv1_connection_errors": snapshot.sv1_connection_errors,
        "template_failures": snapshot.template_failures,
        "last_template_error": snapshot.last_template_error,
        "node_active": snapshot.active_node + 1,
        // The kind of the active template source.
        "template_source": snapshot.template_source.map(|kind| serde_json::json!({
            "kind": match kind {
                super::provider::SourceKind::NodeRpc => "rpc",
                super::provider::SourceKind::TemplateProvider => "tdp",
                super::provider::SourceKind::Token => "token",
            },
            "index": snapshot.active_node,
            "count": snapshot.nodes,
        })),
        "nodes": snapshot.nodes,
        "node_switches": snapshot.node_switches,
        "best_share": snapshot.best_share.as_ref().map(|(difficulty, worker)| {
            serde_json::json!({"difficulty": difficulty, "worker": worker})
        }),
        "recent_blocks": snapshot.recent_blocks.iter().map(|found| serde_json::json!({
            "height": found.height,
            "hash": found.hash,
            "worker": found.worker,
            "seconds_ago": found.found.elapsed().as_secs(),
            "result": found.result,
        })).collect::<Vec<_>>(),
        // Merge-mined token wins, with no address or script.
        "tokens": serde_json::json!({
            "wins": snapshot.token_wins,
            "dropped": snapshot.token_wins_dropped,
            "off": snapshot.tokens_off,
            "refused": snapshot.tokens_refused,
            // TSAFA's claims, as counts.
            "claims": snapshot.token_claims.as_ref().map(token_claims_json),
            "recent": snapshot.recent_token_wins.iter().map(|win| serde_json::json!({
                "token": win.token,
                "height": win.height,
                "worker": win.worker,
                "seconds_ago": win.found.elapsed().as_secs(),
            })).collect::<Vec<_>>(),
        }),
        // The Job Declaration client's state and counts, and the
        // server's, with no identity, token or address.
        "jd_client": snapshot.jd_client.as_ref().map(jd_client_json),
        "jd_server": snapshot.jd_server.as_ref().map(jd_server_json),
        // An ASIC-exclusive token's wins, never a script or an
        // address.
        "header_token": snapshot.header_token.as_ref().map(|token| serde_json::json!({
            "token": token.token,
            "bits": format!("{:08x}", token.bits),
            "wins": token.wins,
            "proven": token.proven,
            "stale": token.stale,
            "dropped": token.dropped,
            "off": token.off,
        })),
        // The template server's counts, with no address.
        "template_server": snapshot.template_server.as_ref().map(template_server_json),
        "sv1_local_rejected": snapshot.sv1_local_rejected,
        "sessions_started": snapshot.sessions_started,
        "device_details": devices,
    });
    // Validated BCH work by payout. Not measured for an
    // ASIC-exclusive token or as a Job Declaration client; work at remote
    // pools is apart (see `ServerStats::work`).
    status["work"] = local_work(snapshot).map_or(serde_json::Value::Null, work_json);
    status["pool_work"] = work_json(&snapshot.pool_work);
    // The node's ZMQ block notices.
    status["block_notices"] = serde_json::json!(snapshot.block_notices);
    status
}

/// The node's ZMQ block notices, on the dashboard.
fn notices_suffix(snapshot: &ServerStats) -> String {
    snapshot
        .block_notices
        .as_ref()
        .map(|summary| format!(" · ZMQ {summary}"))
        .unwrap_or_default()
}

// The devices file
// What: the server writes `<config>.sv2-devices.json`, readable by its owner
// alone: where devices reach it, and each worker's label with its local
// address (and whether that address is shared). `stratum-v2 watch` reads it
// to open a Device panel for a row; every address is checked again before
// use, so an edited file cannot point Pickaxe at a public address.
// Why: the status file is readable by everyone and its lines are printed to
// service logs, so device addresses never go there.
// Look here if: watch cannot control a device, or an address appears in the
// status file.
/// The devices file beside a server's config.
fn devices_path(config_path: &Path) -> PathBuf {
    config_path.with_extension("sv2-devices.json")
}

fn place_name(place: crate::reach::Place) -> &'static str {
    match place {
        crate::reach::Place::ThisComputer => "this-computer",
        crate::reach::Place::LocalNetwork => "local-network",
        crate::reach::Place::Tailscale => "tailscale",
    }
}

fn devices_json(server: &[ConnectLine], devices: &[(String, std::net::IpAddr, bool)]) -> Vec<u8> {
    serde_json::json!({
        "version": 1,
        "server": server
            .iter()
            .map(|line| serde_json::json!({
                "place": place_name(line.place),
                "sv2": line.sv2,
                "url": line.url,
            }))
            .collect::<Vec<_>>(),
        "devices": devices
            .iter()
            .map(|(label, ip, shared)| serde_json::json!({
                "label": label,
                "ip": ip.to_string(),
                "shared": shared,
            }))
            .collect::<Vec<_>>(),
    })
    .to_string()
    .into_bytes()
}

/// The devices file as the watch view reads it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DevicesFile {
    server: Vec<ServerLine>,
    devices: Vec<DeviceLine>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ServerLine {
    place: String,
    sv2: bool,
    url: String,
}

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct DeviceLine {
    label: String,
    ip: Option<std::net::IpAddr>,
    shared: bool,
}

impl DevicesFile {
    fn read(path: &Path) -> Option<Self> {
        serde_json::from_slice(&fs::read(path).ok()?).ok()
    }

    /// The address of the worker with this label, only on the local network
    /// or Tailscale, and never a shared one.
    fn target(&self, label: &str) -> Result<std::net::IpAddr, AddressIssue> {
        let line = self
            .devices
            .iter()
            .find(|line| line.label == label)
            .ok_or(AddressIssue::Unknown)?;
        if line.shared {
            return Err(AddressIssue::Shared);
        }
        line.ip
            .filter(|ip| super::device_api::queryable(*ip))
            .ok_or(AddressIssue::Unknown)
    }

    fn server_urls(&self) -> Vec<(crate::reach::Place, bool, String)> {
        self.server
            .iter()
            .filter_map(|line| {
                let place = match line.place.as_str() {
                    "this-computer" => crate::reach::Place::ThisComputer,
                    "local-network" => crate::reach::Place::LocalNetwork,
                    "tailscale" => crate::reach::Place::Tailscale,
                    _ => return None,
                };
                Some((place, line.sv2, line.url.clone()))
            })
            .collect()
    }
}

/// The Device panel for a row of the watch view, from the
/// server's devices file; refused when the file cannot be read.
fn watch_panel(devices_file: &Path, row: &WorkerLine) -> DevicePanel {
    let file = DevicesFile::read(devices_file);
    let target = match &file {
        Some(file) => file.target(&row.label),
        None => Err(AddressIssue::Unlisted),
    };
    let mut view = DevicePanel::for_line(
        row.label.clone(),
        row.connected,
        row.model.as_deref(),
        row.firmware.as_deref(),
        row.power_w,
        target,
    );
    if let Some(file) = &file {
        view.set_server_urls(file.server_urls());
    }
    view.set_donation(row.donation_bps, row.own_donation_bps);
    view
}

/// Replaces the status file whole, so a reader never sees half of it.
fn write_status(path: &Path, status: &serde_json::Value) -> std::io::Result<()> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(format!(".tmp-{:016x}", rand::random::<u64>()));
    let temp = PathBuf::from(temp);
    fs::write(&temp, status.to_string())?;
    fs::rename(&temp, path).inspect_err(|_| {
        let _ = fs::remove_file(&temp);
    })
}

/// The saved best share.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WatchBest {
    difficulty: f64,
    worker: String,
}

/// A saved found block.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WatchBlock {
    height: u32,
    worker: String,
    seconds_ago: u64,
    result: Option<String>,
}

/// The saved status as `stratum-v2 watch` reads it.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WatchStatus {
    network: String,
    /// The pool in pool mode.
    upstream: Option<String>,
    /// The node's client and version in local mode.
    node: Option<String>,
    /// Which node of several templates come from (1-based).
    node_active: usize,
    nodes: usize,
    /// The best share since start and the latest blocks found.
    best_share: Option<WatchBest>,
    recent_blocks: Vec<WatchBlock>,
    updated: u64,
    ready: bool,
    height: Option<u32>,
    donation: String,
    donation_summary: Option<String>,
    shares_accepted: u64,
    shares_rejected: u64,
    blocks_accepted: u64,
    blocks_pending: usize,
    device_details: Vec<WorkerLine>,
    /// Job Declaration, as the client and as a pool.
    jd_client: Option<WatchJdClient>,
    jd_server: Option<WatchJdServer>,
    /// The validated work split, from servers that save it:
    /// this server's own jobs (absent when not measured), and remote pools'.
    work: Option<WatchWork>,
    pool_work: Option<WatchWork>,
}

/// The donation's and fee's fractions of validated work.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WatchWork {
    donation_fraction: Option<f64>,
    fee_fraction: Option<f64>,
}

/// The Job Declaration client's part of the saved status.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WatchJdClient {
    state: String,
    mode: String,
    custom_jobs: u64,
    refused: u64,
    fallbacks: u64,
}

/// The Job Declaration server's part of the saved status.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct WatchJdServer {
    clients: u64,
    custom_jobs: u64,
    refused: u64,
    blocks: u64,
}

impl WatchStatus {
    /// Job Declaration's lines, when it is on.
    fn job_declaration(&self) -> String {
        let mut text = String::new();
        if let Some(jd) = &self.jd_client {
            text.push_str(&format!(
                "\nJob Declaration ({}): {} · {} custom jobs · {} refused · {} fallbacks",
                jd.mode, jd.state, jd.custom_jobs, jd.refused, jd.fallbacks
            ));
        }
        if let Some(jd) = &self.jd_server {
            text.push_str(&format!(
                "\nJob Declaration clients {} · {} custom jobs · {} refused · {} blocks",
                jd.clients, jd.custom_jobs, jd.refused, jd.blocks
            ));
        }
        text
    }

    /// The workers page header, with how old the saved status is.
    fn header(&self, now: u64) -> String {
        let age = now.saturating_sub(self.updated);
        let online = self
            .device_details
            .iter()
            .filter(|row| row.connected)
            .count();
        let rate: f64 = self
            .device_details
            .iter()
            .filter(|row| row.connected)
            .filter_map(|row| row.hashrate_estimate)
            .sum();
        let freshness = if age > 5 {
            format!("Server not updating; last status {}", ago(Some(age)))
        } else {
            "Live".to_owned()
        };
        if let Some(pool) = &self.upstream {
            return format!(
                "{} · Pool {pool} (SV2, encrypted) · {freshness}\n{online} of {} workers online · {} · Shares {} accepted / {} rejected",
                self.network,
                self.device_details.len(),
                crate::telemetry::format_hash_rate(rate),
                self.shares_accepted,
                self.shares_rejected,
            ) + &self.job_declaration();
        }
        format!(
            "{} · Node {}{} · Height {} · {freshness}\n{online} of {} workers online · {} · Shares {} accepted / {} rejected · Blocks {} accepted / {} pending",
            self.network,
            if self.ready { "Ready" } else { "Waiting" },
            node_suffix(self.node.as_deref())
                + &if self.nodes > 1 {
                    format!(" · node {} of {}", self.node_active, self.nodes)
                } else {
                    String::new()
                },
            self.height
                .map(|height| height.to_string())
                .unwrap_or_else(|| "Waiting".into()),
            self.device_details.len(),
            crate::telemetry::format_hash_rate(rate),
            self.shares_accepted,
            self.shares_rejected,
            self.blocks_accepted,
            self.blocks_pending,
        ) + &self.records(age)
            + &self.job_declaration()
    }

    /// The third header line: the best share and the latest blocks found,
    /// their ages counted to now.
    fn records(&self, age: u64) -> String {
        let best = self
            .best_share
            .as_ref()
            .map(|best| {
                format!(
                    "{} by {}",
                    format_difficulty(Some(best.difficulty)),
                    best.worker
                )
            })
            .unwrap_or_else(|| "none yet".into());
        let blocks: Vec<String> = self
            .recent_blocks
            .iter()
            .rev()
            .take(3)
            .map(|found| {
                format!(
                    "#{} {} {} {}",
                    found.height,
                    found.worker,
                    found.result.as_deref().unwrap_or("waiting"),
                    ago(Some(found.seconds_ago + age))
                )
            })
            .collect();
        format!(
            "\nBest share {best} · Recent blocks {}",
            if blocks.is_empty() {
                "none yet".to_owned()
            } else {
                blocks.join(", ")
            }
        )
    }

    /// The rows, with share ages counted to now rather than to the save.
    fn rows(&self, now: u64) -> Vec<WorkerLine> {
        let age = now.saturating_sub(self.updated);
        self.device_details
            .iter()
            .cloned()
            .map(|mut row| {
                row.last_share_seconds = row.last_share_seconds.map(|s| s.saturating_add(age));
                row
            })
            .collect()
    }
}

/// `stratum-v2 watch`: the workers table of a server running elsewhere on
/// this machine, such as a service started with --no-tui. Read-only: it reads
/// the status the server saves each second and never touches the server.
// The watch view controls devices
// What: `stratum-v2 watch` highlights a row like the server's workers page,
// and Enter opens the same Device panel. It acts on the devices itself, with
// the addresses from the server's owner-only devices file and the server's
// saved logins; it never talks to the server.
// Why: a server running as a service had no way to control its devices.
// Look here if: watch opens the wrong device, or cannot control any.
fn watch(config_path: &Path) -> Result<(), String> {
    let path = status_path(config_path);
    let devices_file = devices_path(config_path);
    let fleet = Arc::new(Fleet::new());
    // Without the server's logins, devices answer their default ones.
    let _ = fleet.load_logins(config_path);
    let mut terminal = TerminalSession::enter()?;
    let mut selection = Selection::default();
    let mut panel: Option<DevicePanel> = None;
    loop {
        let now = unix_now();
        let status = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<WatchStatus>(&text).ok());
        let (header, rows) = match &status {
            Some(status) => (status.header(now), status.rows(now)),
            None => (
                format!(
                    "Waiting for the server's status at {}\nStart the server, or pass the same --config it uses.",
                    path.display()
                ),
                Vec::new(),
            ),
        };
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        selection.follow(&labels);
        terminal
            .terminal
            .draw(|frame| match panel.as_ref() {
                Some(view) => super::panel::render(frame, view),
                None => render_workers(
                    frame,
                    &header,
                    &rows,
                    &mut selection.table,
                    WATCH_FOOTER,
                    &[],
                ),
            })
            .map_err(|_| "cannot draw workers table")?;
        if event::poll(Duration::from_millis(500)).map_err(|_| "cannot read terminal")? {
            if let Event::Key(key) = event::read().map_err(|_| "cannot read terminal")? {
                if key.kind != KeyEventKind::Press {
                    continue;
                }
                // The panel takes every key, so `q` there never quits.
                if let Some(view) = panel.as_mut() {
                    if view.handle_key(key, &fleet) {
                        panel = None;
                    }
                    continue;
                }
                match key.code {
                    KeyCode::Char('q') | KeyCode::Esc => break,
                    KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => break,
                    _ if super::panel::opens_panel(&key, true) => {
                        if let Some(row) = selection.index().and_then(|index| rows.get(index)) {
                            let view = watch_panel(&devices_file, row);
                            view.identify(&fleet);
                            panel = Some(view);
                        }
                    }
                    code => selection.step(code, &labels),
                }
            }
        }
    }
    Ok(())
}

/// A public pool's note after the donation: each miner's blocks pay them,
/// and the operator's fee comes off what the donation leaves.
/// Named by its mode: "Public Solo Endpoint, fee 2.00%
/// from coinbase", or "Non-custodial Pool" or "P2Pool v2".
fn public_pool_suffix(public: Option<&super::payout::PublicPool>, mode: &str) -> String {
    match public.map(|public| public.fee) {
        None => String::new(),
        Some(None) => format!(" · {mode}, no fee"),
        Some(Some(fee)) => format!(" · {mode}, fee {} from {}", fee.rate, fee.mode),
    }
}

/// The share target of a pool difficulty: difficulty 1 is the target of
/// compact bits 0x1d00ffff, so 4096 is the default start (0x1b0ffff0).
/// Also the SV1 adapter's start-difficulty clamp (`sv1::Lane::new`).
pub(super) fn difficulty_target(difficulty: u64) -> Result<super::template::Hash, String> {
    if difficulty == 0 || difficulty > 1 << 48 {
        return Err("--start-difficulty must be from 1 to 2^48".into());
    }
    let target = (num_bigint::BigUint::from(0xffffu32) << 208u32) / difficulty;
    let mut bytes = target.to_bytes_le();
    bytes.resize(32, 0);
    bytes
        .try_into()
        .map_err(|_| "--start-difficulty is out of range".into())
}

/// The overview's records: the best share since start and the latest blocks
/// found, newest first, as "#327035 rig1 accepted 2m ago".
/// The Job Declaration client's line on the overview, when this
/// server declares its templates to a pool.
fn jd_client_line(stats: &ServerStats, pool: Option<&str>) -> String {
    let Some(jd) = &stats.jd_client else {
        return String::new();
    };
    let pool = pool
        .and_then(|pools| pools.split(" → ").next())
        .unwrap_or("the pool");
    // Full-Template: the declarations, those dropped and the blocks pushed.
    let full = if jd.mode == super::jd::JdMode::FullTemplate.as_str() {
        format!(
            " · {} declared · {} dropped · {} blocks pushed",
            jd.declared, jd.dropped, jd.pushed
        )
    } else {
        String::new()
    };
    format!(
        "\nJob Declaration at {pool} ({}): {} · {} custom jobs · {} refused{full} · {} shares \
         sent ({} accepted, {} rejected) · {} fallbacks{}",
        jd.mode,
        jd.state,
        jd.custom_jobs,
        jd.refused,
        jd.forwarded,
        jd.accepted,
        jd.rejected,
        jd.fallbacks,
        jd.last_error
            .as_deref()
            .map(|error| format!(" (last: {error})"))
            .unwrap_or_default(),
    )
}

/// The Job Declaration server's line on the overview, when the
/// pool accepts miners' own templates.
fn jd_line(stats: &ServerStats) -> String {
    let Some(jd) = &stats.jd_server else {
        return String::new();
    };
    // Full-Template: the declarations and what checks them, and the pool's
    // node's answers on their blocks.
    let (declared, blocks) = match jd.validator {
        Some(validator) => (
            format!(
                " · {} declared ({} missing-transaction rounds, {} checked: {validator})",
                jd.declared, jd.missing_rounds, jd.validations
            ),
            format!(
                "{} blocks · pool's node: {} accepted / {} pending / {} rejected",
                jd.blocks, jd.declared_accepted, jd.declared_pending, jd.declared_rejected
            ),
        ),
        None => (
            String::new(),
            format!("{} blocks (their nodes submit them)", jd.blocks),
        ),
    };
    format!(
        "\nJob Declaration clients {} · {} tokens{declared} · {} custom jobs · {} refused{} · \
         {blocks}",
        jd.clients,
        jd.tokens,
        jd.custom_jobs,
        jd.refused,
        jd.last_refusal
            .map(|code| format!(" (last: {code})"))
            .unwrap_or_default(),
    )
}

/// The template server's line on the overview, while it serves
/// templates or holds relayed blocks.
fn templates_line(stats: &ServerStats) -> String {
    let Some(templates) = &stats.template_server else {
        return String::new();
    };
    let refused = templates.invalid + templates.refused_locally;
    format!(
        "\nTemplate clients {} · {} templates sent · {} withheld · Pool blocks relayed {} \
         accepted / {} pending / {} rejected{}",
        templates.clients,
        templates.sent,
        templates.withheld,
        templates.relay_accepted + templates.once_accepted,
        templates.relay_pending,
        templates.relay_rejected,
        if refused > 0 {
            format!(" · {refused} solutions refused")
        } else {
            String::new()
        }
    )
}

/// This server's own validated work, when its split is
/// measured: not for an ASIC-exclusive token (a time-based donation) nor as a
/// Job Declaration client (the pool's coinbase carries the donation).
fn local_work(stats: &ServerStats) -> Option<&super::server::WorkSplit> {
    (stats.header_token.is_none() && stats.jd_client.is_none()).then_some(&stats.work)
}

fn work_json(work: &super::server::WorkSplit) -> serde_json::Value {
    serde_json::json!({
        "personal": work.personal,
        "donation": work.donation,
        "fee": work.fee,
        "donation_fraction": work.shares().map(|(donation, _)| donation),
        "fee_fraction": work.shares().map(|(_, fee)| fee),
    })
}

/// TSAFA's claim counts for the status file (never an
/// address or a script).
fn token_claims_json(claims: &super::merge::hub::ClaimCounts) -> serde_json::Value {
    serde_json::json!({
        "token": claims.token,
        "vaults": claims.vaults,
        "waiting": claims.waiting,
        "sent": claims.sent,
        "confirmed": claims.confirmed,
        "lost": claims.lost,
        "failed": claims.failed,
        "error": claims.error,
    })
}

fn records_line(stats: &ServerStats) -> String {
    let best = stats
        .best_share
        .as_ref()
        .map(|(difficulty, worker)| format!("{} by {worker}", format_difficulty(Some(*difficulty))))
        .unwrap_or_else(|| "none yet".into());
    let blocks = stats
        .recent_blocks
        .iter()
        .rev()
        .take(3)
        .map(|found| {
            format!(
                "#{} {} {} {}",
                found.height,
                found.worker,
                found.result.unwrap_or("waiting"),
                ago(Some(found.found.elapsed().as_secs()))
            )
        })
        .collect::<Vec<_>>();
    // Merge-mined token wins, when a token is merge-mined.
    let tokens = match (&stats.tokens_off, stats.recent_token_wins.back()) {
        (Some(off), _) => format!(" · Tokens off: {off}"),
        (None, Some(last)) => format!(
            " · Token wins {} (last: {} at #{} by {}{})",
            stats.recent_token_wins.len(),
            last.token,
            last.height,
            last.worker,
            if stats.token_wins_dropped > 0 {
                format!("; {} dropped", stats.token_wins_dropped)
            } else {
                String::new()
            }
        ),
        (None, None) => String::new(),
    };
    // A job whose coinbase failed the own-root check
    // mines BCH alone; the dashboard says why.
    let tokens = match stats.tokens_refused {
        Some(reason) => format!("{tokens} · Token merge mining refused for a job: {reason}"),
        None => tokens,
    };
    // TSAFA's claims.
    let tokens = match &stats.token_claims {
        Some(claims) => format!(
            "{tokens} · {} claims: {} confirmed, {} sent, {} waiting, {} lost, {} failed ({} vaults){}",
            claims.token,
            claims.confirmed,
            claims.sent,
            claims.waiting,
            claims.lost,
            claims.failed,
            claims.vaults,
            claims
                .error
                .as_deref()
                .map(|error| format!("; {error}"))
                .unwrap_or_default()
        ),
        None => tokens,
    };
    // An ASIC-exclusive token's wins.
    let header = stats
        .header_token
        .as_ref()
        .map(|token| match &token.off {
            Some(off) => format!(" · {} off: {off}", token.token),
            None => format!(
                " · {} · difficulty {} · wins {} ({} proven, {} stale, {} dropped)",
                token.token,
                token_difficulty(token.bits),
                token.wins,
                token.proven,
                token.stale,
                token.dropped
            ),
        })
        .unwrap_or_default();
    format!(
        "Best share {best} · Recent blocks {}{tokens}{header}",
        if blocks.is_empty() {
            "none yet".into()
        } else {
            blocks.join(", ")
        }
    )
}

/// After "Node Ready": the node's client while templates come from the node
/// it was read from (the first in failover order), and which node of
/// several, such as " (Bitcoin Cash Node 29.1.0) · node 1 of 2".
/// A token's difficulty from its compact target; below 1 (test
/// targets) in scientific notation.
fn token_difficulty(bits: u32) -> String {
    let difficulty = super::merge::hub::difficulty_for_bits(bits);
    if difficulty < 1.0 {
        format!("{difficulty:.2e}")
    } else {
        format_difficulty(Some(difficulty))
    }
}

fn node_label(client: Option<&str>, stats: &ServerStats) -> String {
    // An ASIC-exclusive token needs no node.
    if stats.template_source == Some(super::provider::SourceKind::Token) {
        return " · no node: an ASIC-exclusive token instead of BCH".into();
    }
    // Templates from a template provider say so.
    if stats.template_source == Some(super::provider::SourceKind::TemplateProvider) {
        return format!(
            " · templates from template provider {} of {}",
            stats.active_node + 1,
            stats.nodes
        );
    }
    let mut label = node_suffix(client.filter(|_| stats.active_node == 0));
    if stats.nodes > 1 {
        label.push_str(&format!(
            " · node {} of {}",
            stats.active_node + 1,
            stats.nodes
        ));
    }
    label
}

/// The node's client after "Node Ready", such as " (Bitcoin Cash Node 29.1.0)".
fn node_suffix(client: Option<&str>) -> String {
    client
        .map(|client| format!(" ({client})"))
        .unwrap_or_default()
}

/// What preflight found: the nodes (for their identity and
/// client), every template source in failover order, and its first template.
type Preflight = (
    Vec<NativeNodeRpc>,
    Vec<Box<dyn TemplateSource>>,
    BchTemplate,
);

// Mixed failover
// What: the template providers (in their order), then the nodes (in theirs)
// are tried, and the first that gives a verified template goes first; the
// server then fails over across all of them. A provider's new parent is
// confirmed on this network by the first node, or by the network's Fulcrum
// servers without one.
// Why: a template provider can stand in for the miner's RPC login, and a
// node keeps mining going when the provider is down.
// Look here if: the server starts on another source than expected, or a
// provider is refused at start.
fn preflight_sources(
    config: &RuntimeConfig,
    providers: &[super::tdp::client::TdpAddress],
    reserve: u32,
) -> Result<Preflight, String> {
    if providers.is_empty() {
        let (nodes, template) = preflight(config)?;
        let sources = server::rpc_sources(nodes.clone(), config.network);
        return Ok((nodes, sources, template));
    }
    let endpoints = config.custom_node_endpoints();
    let mut sources: Vec<Box<dyn TemplateSource>> = providers
        .iter()
        .map(|address| {
            Box::new(super::tdp::client::TdpSource::new(
                address.clone(),
                reserve,
                chain_guard(config),
            )) as Box<dyn TemplateSource>
        })
        .collect();
    sources.extend(server::rpc_sources(
        endpoints
            .iter()
            .map(|endpoint| NativeNodeRpc::new((*endpoint).to_owned()))
            .collect(),
        config.network,
    ));
    let nodes = endpoints
        .iter()
        .map(|endpoint| NativeNodeRpc::new((*endpoint).to_owned()))
        .collect();
    let mut reason = "template provider sent no template";
    for index in 0..sources.len() {
        match sources[index].refresh() {
            Ok((_, template)) => {
                let template = template.clone();
                sources.rotate_left(index);
                return Ok((nodes, sources, template));
            }
            Err(error) => reason = server::template_reason(&error),
        }
    }
    Err(format!(
        "no configured template provider or BCH node supplied a synchronized template for the \
         selected network ({reason})"
    ))
}

/// Confirms a provider's parent on the selected network: by the
/// first configured node, or by the network's Fulcrum servers.
/// Gives the parent's time (from the same header) on a network
/// that allows minimum-difficulty blocks.
fn chain_guard(config: &RuntimeConfig) -> super::tdp::client::Guard {
    let network = config.network;
    let node = config
        .custom_node_endpoints()
        .first()
        .map(|node| node.to_string());
    let fulcrum = config.electrum_endpoints();
    Box::new(move |previous, height| {
        let mut display = *previous;
        display.reverse();
        let display = hex::encode(display);
        let parent = height.checked_sub(1).ok_or("no parent")?;
        if let Some(node) = &node {
            let header =
                crate::node::rpc_call(node, "getblockheader", serde_json::json!([display, true]))?;
            if header.get("hash").and_then(serde_json::Value::as_str) != Some(display.as_str())
                || header.get("height").and_then(serde_json::Value::as_u64)
                    != Some(u64::from(parent))
            {
                return Err("the parent is not on this network".into());
            }
            if !network.allows_min_difficulty_blocks() {
                return Ok(None);
            }
            return header
                .get("time")
                .and_then(serde_json::Value::as_u64)
                .and_then(|time| u32::try_from(time).ok())
                .map(Some)
                .ok_or_else(|| "the node omitted the parent's time".to_owned());
        }
        let mut session = crate::electrum::ElectrumSession::connect_failover_for_deployment(
            &fulcrum,
            crate::config::MiningToken::Photon.photon_deployment(network),
        )?;
        let header = session.rpc("blockchain.block.header", serde_json::json!([parent]))?;
        let bytes = hex::decode(header.as_str().ok_or("malformed header")?)
            .map_err(|_| "malformed header")?;
        if bytes.len() != 80 {
            return Err("malformed header".into());
        }
        let mut hash = super::template::double_sha256(&bytes);
        hash.reverse();
        if hex::encode(hash) != display {
            return Err("the parent is not on this network".into());
        }
        Ok(network
            .allows_min_difficulty_blocks()
            .then(|| u32::from_le_bytes([bytes[68], bytes[69], bytes[70], bytes[71]])))
    })
}

/// The configured nodes in failover order, starting with the first one that
/// gives a synchronized template, and that template.
fn preflight(config: &RuntimeConfig) -> Result<(Vec<NativeNodeRpc>, BchTemplate), String> {
    let endpoints = config.custom_node_endpoints();
    if endpoints.is_empty() {
        return Err("configure your BCHN RPC connection before starting BCH ASIC mining".into());
    }
    let mut reason = "node RPC unavailable";
    for (index, endpoint) in endpoints.iter().enumerate() {
        let mut provider =
            TemplateProvider::new(NativeNodeRpc::new((*endpoint).to_owned()), config.network);
        match provider.refresh() {
            // The others follow in their order, as the server's
            // failover list.
            Ok((_, template)) => {
                let nodes = endpoints[index..]
                    .iter()
                    .chain(&endpoints[..index])
                    .map(|endpoint| NativeNodeRpc::new((*endpoint).to_owned()))
                    .collect();
                return Ok((nodes, template.clone()));
            }
            // The last node's reason, such as a refused login or a node on
            // another network, instead of a bare failure.
            Err(error) => reason = server::template_reason(&error),
        }
    }
    Err(format!(
        "no configured BCH node supplied a synchronized template for the selected network ({reason})"
    ))
}

pub(crate) fn load_authority(path: &Path) -> Result<[u8; 32], String> {
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent).map_err(|_| "cannot create authority directory")?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            // Lock down the empty file before any secret bytes are written.
            config::restrict_private_config(path).map_err(|_| "cannot protect authority file")?;
            let secret = loop {
                let candidate = rand::random::<[u8; 32]>();
                if server::authority_public(&candidate).is_ok() {
                    break candidate;
                }
            };
            file.write_all(&secret)
                .and_then(|()| file.sync_all())
                .map_err(|_| "cannot save authority key")?;
            Ok(secret)
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let metadata =
                fs::symlink_metadata(path).map_err(|_| "cannot inspect authority file")?;
            if !metadata.is_file() || metadata.len() != 32 {
                return Err("invalid authority file; refusing to replace it".into());
            }
            config::restrict_private_config(path).map_err(|_| "cannot protect authority file")?;
            let mut secret = [0; 32];
            fs::File::open(path)
                .and_then(|mut file| file.read_exact(&mut secret))
                .map_err(|_| "cannot read authority key")?;
            server::authority_public(&secret)?;
            Ok(secret)
        }
        Err(_) => Err("cannot create authority file".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_u_says_about_an_update_takes_the_workers_notes_line() {
        assert_eq!(serve_footer(None, false), SERVE_FOOTER);
        let said = serve_footer(Some("Downloading Pickaxe v0.0.5…"), false);
        let lines: Vec<&str> = said.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0], SERVE_FOOTER.lines().next().unwrap());
        assert_eq!(lines[1], "Downloading Pickaxe v0.0.5…");
    }

    // What: `p` reads your own P2Pool's API, a joined node's as given, its
    // preparation node's, or port 46884 on the pool's host when the login
    // names a share address; at a pool that is not P2Pool there is no `p`,
    // and the footers say whether there is.
    // Look here if: p2pool_screens_api or the footers change.
    #[test]
    fn p_opens_the_screens_of_the_p2pool_node_this_server_runs_or_joins() {
        let pool = |identity: &str| super::super::sv1::Upstream {
            address: "pool.example:3336".into(),
            authority: [0; 32],
            identity: identity.into(),
            remote: true,
            donation: None,
            public: false,
            prefer: None,
            fixed_version: false,
            miners: None,
            serving: None,
            primary: None,
            start_difficulty: None,
            devices: None,
        };
        let share = pool("bchtest:qpayout,p2p=bchtest:qshare");
        let plain = pool("bchtest:qpayout");
        assert_eq!(
            p2pool_screens_api(true, None, None, Some(&share)).unwrap(),
            Some("http://127.0.0.1:46860".into())
        );
        assert_eq!(
            p2pool_screens_api(
                false,
                Some("http://pool.example:46885/"),
                None,
                Some(&plain)
            )
            .unwrap(),
            Some("http://pool.example:46885".into())
        );
        assert!(p2pool_screens_api(false, Some("pool.example:46885"), None, Some(&plain)).is_err());
        assert_eq!(
            p2pool_screens_api(
                false,
                None,
                Some("https://pool.example/api/jd_prepare"),
                Some(&share)
            )
            .unwrap(),
            Some("https://pool.example/api".into())
        );
        assert_eq!(
            p2pool_screens_api(false, None, None, Some(&share)).unwrap(),
            Some("http://pool.example:46884".into())
        );
        assert_eq!(
            p2pool_screens_api(false, None, None, Some(&plain)).unwrap(),
            None
        );
        assert_eq!(p2pool_screens_api(false, None, None, None).unwrap(), None);
        for footer in [SERVE_FOOTER_P2POOL, OVERVIEW_FOOTER_P2POOL] {
            assert!(footer.contains("p  P2Pool"), "{footer}");
        }
        for footer in [SERVE_FOOTER, OVERVIEW_FOOTER] {
            assert!(!footer.contains("P2Pool"), "{footer}");
        }
        assert_eq!(serve_footer(None, true), SERVE_FOOTER_P2POOL);
        assert!(serve_footer(Some("Downloading…"), true).starts_with("Tab  Overview · ↑/↓  Select"));
    }

    /// A `stratum-v2 serve` command line: the devices' SV1 port, then
    /// the arguments given.
    fn serve(extra: &[&str]) -> StratumV2Command {
        let mut args = vec!["--sv1-listen", "127.0.0.1:0"];
        args.extend_from_slice(extra);
        serve_raw(&args)
    }

    /// A `stratum-v2 serve` command line with only the arguments given.
    fn serve_raw(extra: &[&str]) -> StratumV2Command {
        let mut args = vec!["pickaxe", "stratum-v2", "serve"];
        args.extend_from_slice(extra);
        match <crate::cli::Cli as clap::Parser>::try_parse_from(args)
            .unwrap()
            .command
        {
            Some(crate::cli::Commands::StratumV2 { command }) => command,
            _ => panic!("not a stratum-v2 command"),
        }
    }

    // What: --own-p2pool without --sv1-listen is refused, except for the
    // service, which takes its ports from the saved ASIC setup.
    // Look here if: the service's command line or check_pool_flags change.
    #[test]
    fn own_p2pool_without_sv1_listen_is_refused_unless_service() {
        let parse = |args: &[&str]| match <crate::cli::Cli as clap::Parser>::try_parse_from(
            ["pickaxe", "stratum-v2", "serve"].iter().chain(args),
        )
        .unwrap()
        .command
        {
            Some(crate::cli::Commands::StratumV2 { command }) => command,
            _ => panic!("not a stratum-v2 command"),
        };
        let error = check_pool_flags(&parse(&["--own-p2pool"])).unwrap_err();
        assert!(error.contains("--sv1-listen"), "{error}");
        check_pool_flags(&parse(&["--own-p2pool", "--service"])).unwrap();
        check_pool_flags(&parse(&["--own-p2pool", "--sv1-listen", "0.0.0.0:3333"])).unwrap();
    }

    // The operator's settings and what P2Pool cannot do
    // What: --pool-fee and --pool-fee-address (with --public), --pool-tag
    // and P2Pool's own settings become P2Pool's fee in basis points, fee
    // address, signature and donation; fee modes work and both, a
    // signature over 16 bytes, a fee over 10% and miners' own templates
    // are refused with --own-p2pool, fallback pools with --public only
    // with --own-p2pool, and --pool-tag with --upstream only with
    // --job-declaration.
    // Look here if: `check_pool_flags` or `own_options` change.
    #[test]
    fn pool_mode_flags_reach_p2pools_config_and_what_p2pool_cannot_do_is_refused() {
        let network = config::MiningNetwork::Chipnet;
        let payout = crate::tx::cashaddr_with_version(0, &[3; 20], network);
        let fee_address = crate::tx::cashaddr_with_version(8, &[4; 20], network);
        let mut config = RuntimeConfig {
            network,
            payout_address: payout.clone(),
            ..RuntimeConfig::default()
        };
        for mode in ["work", "both"] {
            let error = check_pool_flags(&serve(&[
                "--own-p2pool",
                "--public",
                "--pool-fee",
                "2",
                "--pool-fee-mode",
                mode,
            ]))
            .unwrap_err();
            assert!(error.contains("coinbase"), "{error}");
        }
        check_pool_flags(&serve(&[
            "--own-p2pool",
            "--public",
            "--pool-fee-mode",
            "coinbase",
            "--fallback-pool",
            "stratum2+tcp://a.example:3336/KEY",
        ]))
        .unwrap();
        // A Public Solo Endpoint keeps its own node: no fallback pools.
        assert!(check_pool_flags(&serve(&[
            "--public",
            "--fallback-pool",
            "stratum2+tcp://a.example:3336/KEY",
        ]))
        .unwrap_err()
        .contains("--own-p2pool"));
        assert!(check_pool_flags(&serve(&[
            "--own-p2pool",
            "--public",
            "--accept-job-declaration"
        ]))
        .is_err());
        // The pool name at a pool only with Job Declaration, which sends it.
        let at_pool = ["--upstream", "pool.example:3336", "--pool-tag", "MyPool"];
        assert!(check_pool_flags(&serve(&at_pool))
            .unwrap_err()
            .contains("--job-declaration"));
        check_pool_flags(&serve(&[&at_pool[..], &["--job-declaration"]].concat())).unwrap();
        // An adapter needs a device port: SV1 devices at --sv1-listen, SV2
        // devices at --listen, and one of the two must be given. The
        // `serve` helper passes --sv1-listen already, so these parse alone.
        assert!(
            check_pool_flags(&serve_raw(&["--upstream", "pool.example:3336"]))
                .unwrap_err()
                .contains("neither was given")
        );
        assert!(check_pool_flags(&serve_raw(&[
            "--upstream",
            "pool.example:3336",
            "--listen",
            "0.0.0.0:3344",
        ]))
        .is_ok());
        assert!(check_pool_flags(&serve(&[
            "--upstream",
            "pool.example:3336",
            "--listen",
            "0.0.0.0:3344",
        ]))
        .is_ok());
        // The operator's settings, as P2Pool takes them.
        config.p2pool = config::SavedP2Pool {
            donation: Some("0.5".parse().unwrap()),
            standalone: true,
            node_p2p: Some("192.168.1.20:48333".into()),
        };
        let options = own_options(
            &serve(&[
                "--own-p2pool",
                "--public",
                "--pool-fee",
                "2.5",
                "--pool-fee-address",
                &fee_address,
                "--pool-tag",
                "/MyPool/",
            ]),
            &config,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            options.operator,
            Some(crate::p2pool::launch::Operator {
                fee: Some((250, fee_address.clone())),
                signature: Some("/MyPool/".into()),
                donation: 50,
            })
        );
        assert!(options.standalone);
        assert_eq!(options.node_p2p.as_deref(), Some("192.168.1.20:48333"));
        // For your own devices: no fee; P2Pool's donation defaults to 1%.
        config.p2pool = config::SavedP2Pool::default();
        let options = own_options(&serve(&["--own-p2pool"]), &config)
            .unwrap()
            .unwrap();
        let operator = options.operator.unwrap();
        assert_eq!((operator.fee, operator.donation), (None, 100));
        assert!(!options.standalone);
        // P2Pool fits the pool signature itself: a long one goes as given.
        let options = own_options(
            &serve(&[
                "--own-p2pool",
                "--pool-tag",
                " /A Pool Name Longer Than 24/ ",
            ]),
            &config,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            options.operator.unwrap().signature.as_deref(),
            Some("/A Pool Name Longer Than 24/")
        );
        // The limits of P2Pool.
        assert!(own_options(
            &serve(&["--own-p2pool", "--public", "--pool-fee", "10.5"]),
            &config
        )
        .unwrap_err()
        .contains("10%"));
        config.p2pool.donation = Some("10.5".parse().unwrap());
        assert!(own_options(&serve(&["--own-p2pool"]), &config)
            .unwrap_err()
            .contains("0.5 steps"));
        assert!(own_options(&serve(&[]), &config).unwrap().is_none());
    }

    /// The CLI has the same source requirement as setup;
    /// Electrum headers/UTXOs never stand in for a BCH block template.
    #[test]
    fn fulcrum_cannot_replace_a_bch_node_or_template_provider_at_preflight() {
        for network in [
            config::MiningNetwork::Mainnet,
            config::MiningNetwork::Chipnet,
        ] {
            let mut cfg = RuntimeConfig::default();
            cfg.set_network(network);
            cfg.fulcrum_url = Some("wss://fulcrum.invalid:50004".into());
            assert!(cfg.custom_node_endpoints().is_empty());
            let error = preflight_sources(&cfg, &[], 0)
                .err()
                .expect("no BCH template source");
            assert!(
                error.contains("configure your BCHN RPC connection"),
                "{error}"
            );
        }
    }

    // What: status JSON is ready in pool mode while a remote upstream
    // session is connected, and still follows local template readiness.
    // Look here if: status_json's ready field or the upstream session count
    // changes.
    #[test]
    fn status_json_is_ready_with_a_remote_upstream_session() {
        let mut stats = ServerStats::default();
        let pool = "pool.example:3336";
        let status = status_json(
            "chipnet",
            Some(pool),
            None,
            &stats,
            BchDonation::default(),
            &[],
        );
        assert_eq!(status["ready"], false);
        stats.upstream_sessions = 1;
        let status = status_json(
            "chipnet",
            Some(pool),
            None,
            &stats,
            BchDonation::default(),
            &[],
        );
        assert_eq!(status["ready"], true);
        // A solo server's fallback session is not pool mode.
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(status["ready"], false);
        stats.upstream_sessions = 0;
        stats.template_ready = true;
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(status["ready"], true);
    }

    // What: merge-mined token wins show on the dashboard's records line and
    // in the status file (token, case, height, worker; never an address),
    // and a journal failure says token claims are off.
    // Look here if: records_line or status_json's tokens change.
    #[test]
    fn token_wins_show_on_the_dashboard_and_in_the_status() {
        let mut stats = ServerStats::default();
        assert!(!records_line(&stats).contains("Token"));
        stats.token_wins = 2;
        stats.token_wins_dropped = 1;
        stats.recent_token_wins.push_back(server::FoundTokenWin {
            token: "Pickaxe test token",
            height: 325_909,
            worker: "rig1 #1".into(),
            found: Instant::now(),
        });
        let line = records_line(&stats);
        assert!(
            line.contains(
                "Token wins 1 (last: Pickaxe test token at #325909 by rig1 #1; 1 dropped)"
            ),
            "{line}"
        );
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(status["tokens"]["wins"], 2);
        assert_eq!(status["tokens"]["dropped"], 1);
        assert_eq!(status["tokens"]["recent"][0]["height"], 325_909);
        assert!(status["tokens"]["refused"].is_null());
        // A job refused by the own-root check.
        stats.tokens_refused = Some("output 0 is not this server's token commitment");
        assert!(records_line(&stats).contains(
            "Token merge mining refused for a job: output 0 is not this server's token commitment"
        ));
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(
            status["tokens"]["refused"],
            "output 0 is not this server's token commitment"
        );
        // TSAFA's claims.
        stats.token_claims = Some(crate::stratum_v2::merge::hub::ClaimCounts {
            token: "tSAFA",
            vaults: 4,
            waiting: 1,
            sent: 2,
            confirmed: 3,
            lost: 1,
            failed: 0,
            error: None,
        });
        assert!(records_line(&stats)
            .contains("tSAFA claims: 3 confirmed, 2 sent, 1 waiting, 1 lost, 0 failed (4 vaults)"));
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(status["tokens"]["claims"]["confirmed"], 3);
        stats.tokens_off = Some("token proofs cannot be saved: disk full".into());
        assert!(records_line(&stats).contains("Tokens off: token proofs cannot be saved"));
        assert!(super::super::status_report().contains("merge mining: common format v2"));
    }

    // What: an ASIC-exclusive token's counts show on the overview and in the
    // status file (kind "token"), with no script or address, and the
    // overview says no node is needed.
    // Look here if: the token's dashboard or status lines change.
    // What: validated work is split by the job's payout, and the status JSON
    // reports the donation's and fee's fractions of it.
    // Look here if: `WorkSplit` or the `work` JSON change.
    #[test]
    fn status_reports_the_donation_and_fee_shares_of_validated_work() {
        let mut stats = ServerStats::default();
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert!(status["work"]["donation_fraction"].is_null());
        // 196 personal hashes, 2 donation and 2 fee (a donation flag wins
        // over a fee flag, as a job is one or the other).
        let mut personal = [255; 32];
        personal[31] = 1;
        let one = [255; 32];
        assert_eq!(super::super::telemetry::expected_hashes(&personal), 128.0);
        stats.work.add(&personal, false, false);
        for _ in 0..68 {
            stats.work.add(&one, false, false);
        }
        stats.work.add(&one, true, false);
        stats.work.add(&one, true, true);
        stats.work.add(&one, false, true);
        stats.work.add(&one, false, true);
        assert_eq!(
            (stats.work.personal, stats.work.donation, stats.work.fee),
            (196.0, 2.0, 2.0)
        );
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(status["work"]["personal"], 196.0);
        assert_eq!(status["work"]["donation_fraction"], 0.01);
        assert_eq!(status["work"]["fee_fraction"], 0.01);
        // Work at remote pools is apart from this server's own jobs.
        assert!(status["pool_work"]["donation_fraction"].is_null());
        let mut more = super::super::server::WorkSplit::default();
        more.add(&one, true, false);
        stats.work.merge(more);
        assert_eq!(stats.work.donation, 3.0);
        // Not measured for an ASIC-exclusive token or as a Job Declaration
        // client, whose donations are not this work share.
        stats.jd_client = Some(Default::default());
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert!(status["work"].is_null());
    }

    #[test]
    fn status_json_reports_token_mode_without_scripts_or_addresses() {
        let mut stats = ServerStats {
            template_source: Some(super::super::provider::SourceKind::Token),
            header_token: Some(super::super::merge::source::HeaderSummary {
                token: "Pickaxe ASIC test token",
                bits: 0x207f_ffff,
                wins: 3,
                proven: 2,
                stale: 1,
                dropped: 0,
                off: None,
            }),
            ..ServerStats::default()
        };
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(status["header_token"]["proven"], 2);
        assert_eq!(status["header_token"]["bits"], "207fffff");
        assert_eq!(status["mode"], "asic-token");
        assert_eq!(status["template_source"]["kind"], "token");
        let text = status.to_string();
        assert!(!text.contains("bchtest") && !text.contains("76a914"));
        assert!(
            records_line(&stats).contains(
                "Pickaxe ASIC test token · difficulty 4.66e-10 · wins 3 (2 proven, 1 stale, 0 \
                 dropped)"
            ),
            "{}",
            records_line(&stats)
        );
        if let Some(token) = stats.header_token.as_mut() {
            token.bits = super::super::merge::hub::bits_for_difficulty(1_000_000).unwrap();
        }
        assert!(records_line(&stats).contains("difficulty 1.00M"));
        assert!(node_label(None, &stats).contains("an ASIC-exclusive token instead of BCH"));
        if let Some(token) = stats.header_token.as_mut() {
            token.off = Some("a token win failed its own check".into());
        }
        assert!(records_line(&stats)
            .contains("Pickaxe ASIC test token off: a token win failed its own check"));
    }

    // What: the template server's counts show on the overview and in the
    // status file, which never holds an address; Connection info lists where
    // pools take the templates, numbered after the device lines, with SRI's
    // configuration lines and the key.
    // Look here if: templates_line, status_json's template_server or
    // connect_text's template section changes.
    #[test]
    fn the_template_server_shows_its_counts_and_where_pools_connect() {
        use crate::reach::{Interfaces, Place};
        let mut stats = ServerStats::default();
        assert_eq!(templates_line(&stats), "");
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert!(status["template_server"].is_null());
        // BCH unless an ASIC-exclusive token is mined.
        assert_eq!(status["mode"], "bch");
        assert!(status["jd_server"].is_null());
        assert_eq!(jd_line(&stats), "");
        stats.jd_server = Some(server::JdServerStats {
            clients: 1,
            tokens: 3,
            custom_jobs: 2,
            refused: 1,
            last_refusal: Some("stale-chain-tip"),
            blocks: 1,
            ..Default::default()
        });
        assert!(jd_line(&stats).contains(
            "Job Declaration clients 1 · 3 tokens · 2 custom jobs · 1 refused (last: \
             stale-chain-tip) · 1 blocks (their nodes submit them)"
        ));
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(status["jd_server"]["custom_jobs"], 2);
        assert_eq!(status["jd_server"]["last_refusal"], "stale-chain-tip");
        assert!(status["jd_server"]["full_template"].is_null());
        // A pool that accepts Full-Template shows its
        // declarations, its node check and its node's answers.
        if let Some(jd) = stats.jd_server.as_mut() {
            jd.validator = Some("validateblocktemplate");
            jd.declared = 4;
            jd.missing_rounds = 1;
            jd.validations = 2;
            jd.declared_accepted = 1;
        }
        assert!(jd_line(&stats).contains(
            "3 tokens · 4 declared (1 missing-transaction rounds, 2 checked: \
             validateblocktemplate) · 2 custom jobs"
        ));
        assert!(
            jd_line(&stats).contains("1 blocks · pool's node: 1 accepted / 0 pending / 0 rejected")
        );
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        assert_eq!(status["jd_server"]["full_template"]["declared"], 4);
        assert_eq!(
            status["jd_server"]["full_template"]["validator"],
            "validateblocktemplate"
        );
        stats.template_server = Some(server::TemplateServerStats {
            clients: 2,
            sent: 341,
            withheld: 1,
            solutions: 3,
            invalid: 1,
            refused_locally: 1,
            unsaved: 0,
            relay_pending: 0,
            relay_accepted: 1,
            relay_rejected: 0,
            once_sent: 1,
            once_accepted: 0,
        });
        let line = templates_line(&stats);
        assert!(
            line.contains(
                "Template clients 2 · 341 templates sent · 1 withheld · Pool blocks relayed 1 \
                 accepted / 0 pending / 0 rejected · 2 solutions refused"
            ),
            "{line}"
        );
        let status = status_json("chipnet", None, None, &stats, BchDonation::default(), &[]);
        let templates = &status["template_server"];
        assert_eq!(templates["clients"], 2);
        assert_eq!(templates["sent"], 341);
        assert_eq!(templates["solutions"]["refused_locally"], 1);
        assert_eq!(templates["relayed"]["accepted"], 1);
        assert_eq!(templates["sent_once"]["sent"], 1);
        assert!(!templates.to_string().contains("192.168"));
        let local: std::net::IpAddr = "192.168.0.160".parse().unwrap();
        let interfaces = Interfaces {
            local: Some(local),
            tailscale: None,
        };
        let page = ConnectPage {
            lines: connect_lines(
                Some("0.0.0.0:3336".parse().unwrap()),
                Some("0.0.0.0:3333".parse().unwrap()),
                Some("KEY"),
                interfaces,
            ),
            templates: template_lines(Some("0.0.0.0:48442".parse().unwrap()), interfaces),
            key: Some("KEY".into()),
            mode: ServeMode::Solo,
            job_declaration: false,
            note: None,
        };
        assert_eq!(page.templates[0].place, Place::LocalNetwork);
        let text = connect_text(&page);
        let number = page.lines.len() + 1;
        assert!(
            text.contains(&format!("  {number}  your network   192.168.0.160:48442")),
            "{text}"
        );
        assert!(
            text.contains(
                "[template_provider_type.Sv2Tp]\n  address = \"192.168.0.160:48442\"\n  \
                 public_key = \"KEY\""
            ),
            "{text}"
        );
        assert!(text.contains(&format!("1-{number}  Copy a line")), "{text}");
    }

    // What: the devices file carries this server's addresses and each
    // worker's local address; the watch view takes a worker's address from
    // it only when it is local and not shared, refuses an edited public one,
    // and explains how to run watch when the file cannot be read.
    // Look here if: devices_json, DevicesFile or watch_panel changes.
    #[test]
    fn the_watch_view_controls_devices_only_through_the_owner_only_devices_file() {
        let dir = super::super::journal::TestDirectory::new();
        let config = dir.0.join("chipnet.json");
        let lines = vec![ConnectLine {
            place: crate::reach::Place::LocalNetwork,
            sv2: false,
            url: "stratum+tcp://192.168.0.55:3333".into(),
        }];
        let devices = vec![
            ("rig1 #1".to_owned(), "192.168.0.80".parse().unwrap(), false),
            ("rig2 #2".to_owned(), "100.64.0.9".parse().unwrap(), true),
        ];
        let bytes = devices_json(&lines, &devices);
        crate::config::write_private_atomic(&devices_path(&config), &bytes).unwrap();
        let file = DevicesFile::read(&devices_path(&config)).unwrap();
        assert_eq!(file.target("rig1 #1"), Ok("192.168.0.80".parse().unwrap()));
        assert_eq!(file.target("rig2 #2"), Err(AddressIssue::Shared));
        assert_eq!(file.target("rig9 #9"), Err(AddressIssue::Unknown));
        assert_eq!(
            file.server_urls(),
            vec![(
                crate::reach::Place::LocalNetwork,
                false,
                "stratum+tcp://192.168.0.55:3333".to_owned()
            )]
        );
        // An edited file cannot point at a public address.
        let edited = String::from_utf8(bytes)
            .unwrap()
            .replace("192.168.0.80", "8.8.8.8");
        fs::write(devices_path(&config), edited).unwrap();
        let file = DevicesFile::read(&devices_path(&config)).unwrap();
        assert_eq!(file.target("rig1 #1"), Err(AddressIssue::Unknown));
        // The panel for a watch row; without the file, it explains.
        let row = WorkerLine {
            label: "rig1 #1".into(),
            connected: true,
            model: Some("Avalonminer AvalonNano3s".into()),
            ..WorkerLine::default()
        };
        let missing = dir.0.join("other.json");
        let view = watch_panel(&devices_path(&missing), &row);
        let text = {
            let backend = ratatui::backend::TestBackend::new(100, 40);
            let mut terminal = ratatui::Terminal::new(backend).unwrap();
            terminal
                .draw(|frame| super::super::panel::render(frame, &view))
                .unwrap();
            terminal
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|cell| cell.symbol())
                .collect::<String>()
        };
        assert!(
            text.contains("cannot read the server's list of device"),
            "{text}"
        );
        assert!(text.contains("Run watch as that user"), "{text}");
    }

    #[test]
    fn donation_control_persists_only_the_bch_setting_and_fails_closed() {
        let dir = super::super::journal::TestDirectory::new();
        let path = dir.0.join("settings.json");
        let mut original = config::SavedConfig {
            network: Some("chipnet".into()),
            intensity: Some(70),
            ..Default::default()
        };
        original.save(&path).unwrap();
        let rate = "2.01".parse().unwrap();
        save_donation(&path, None, rate).unwrap();
        original.bch_donation_bps = Some(rate);
        assert_eq!(config::SavedConfig::load(&path).unwrap(), original);
        let mut runtime = RuntimeConfig::default();
        original.apply_to_runtime(&mut runtime).unwrap();
        assert_eq!(runtime.bch_donation, rate);
        assert_eq!(
            runtime.token.fee_policy(runtime.network).scheme.work(),
            [400, 0]
        );
        fs::write(&path, b"broken config").unwrap();
        assert!(save_donation(&path, None, BchDonation::default()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"broken config");
    }

    #[test]
    fn a_donation_step_is_saved_for_the_next_start_only() {
        let dir = super::super::journal::TestDirectory::new();
        let path = dir.0.join("settings.json");
        config::SavedConfig::default().save(&path).unwrap();
        let running = BchDonation::default();
        let saved = || config::SavedConfig::load(&path).unwrap().bch_donation_bps;
        let mut next = None;
        let mut error = None;
        // At the 1% minimum, a step down changes and saves nothing.
        step_donation(running, &mut next, false, &path, None, &mut error);
        assert_eq!((next, saved(), error), (None, None, None));
        // Up one step: saved, and pending beside the running 1%.
        step_donation(running, &mut next, true, &path, None, &mut error);
        let one_and_a_half = "1.5".parse().unwrap();
        assert_eq!(
            (next, saved()),
            (Some(one_and_a_half), Some(one_and_a_half))
        );
        // Steps go on from the pending choice.
        step_donation(running, &mut next, true, &path, None, &mut error);
        assert_eq!(next, Some("2".parse().unwrap()));
        // Back to the running donation: nothing pending, and it is saved.
        step_donation(running, &mut next, false, &path, None, &mut error);
        step_donation(running, &mut next, false, &path, None, &mut error);
        assert_eq!((next, saved()), (None, Some(running)));
        // A save that fails keeps the choice and says so.
        fs::write(&path, b"broken config").unwrap();
        step_donation(running, &mut next, true, &path, None, &mut error);
        assert_eq!(next, None);
        assert!(error.is_some());
    }

    #[test]
    fn workers_page_lists_each_worker_like_a_pool() {
        use super::super::telemetry::{Devices, ShareEvent};
        use ratatui::{backend::TestBackend, Terminal};
        let start = Instant::now();
        let mut devices = Devices::default();
        let first = devices.connect("127.0.0.1:1000".parse().unwrap(), true, start);
        let mut target = [0xff; 32];
        target[26..32].fill(0);
        for second in 1..=40 {
            devices.share(
                first,
                ShareEvent::Accepted(target),
                false,
                start + Duration::from_secs(second),
            );
        }
        devices.share(first, ShareEvent::Rejected("stale job"), true, start);
        // A second worker, highlighted with the arrow keys.
        devices.connect("127.0.0.1:1001".parse().unwrap(), true, start);
        let rows: Vec<WorkerLine> = devices
            .snapshots(start + Duration::from_secs(45))
            .iter()
            .map(WorkerLine::from)
            .collect();
        let labels: Vec<&str> = rows.iter().map(|row| row.label.as_str()).collect();
        let mut selection = Selection::default();
        selection.follow(&labels);
        selection.step(KeyCode::Down, &labels);
        let mut terminal = Terminal::new(TestBackend::new(180, 20)).unwrap();
        terminal
            .draw(|f| {
                render_workers(
                    f,
                    "Chipnet · Node Ready · 2 of 2 workers online",
                    &rows,
                    &mut selection.table,
                    SERVE_FOOTER,
                    &[],
                )
            })
            .unwrap();
        let buffer = terminal.backend().buffer().clone();
        let text: String = buffer.content.iter().map(|c| c.symbol()).collect();
        // Only the highlighted row is shown reversed.
        let line_of = |label: &str| {
            (0..buffer.area.height)
                .find(|&y| {
                    (0..buffer.area.width)
                        .map(|x| buffer[(x, y)].symbol())
                        .collect::<String>()
                        .contains(label)
                })
                .unwrap()
        };
        let reversed = |y: u16| buffer[(2, y)].modifier.contains(Modifier::REVERSED);
        assert!(reversed(line_of(&rows[1].label)));
        assert!(!reversed(line_of(&rows[0].label)));
        assert!(text.contains("Workers · 2 · row 2 selected"), "{text}");
        assert!(text.contains("Enter  Device panel"));
        for column in [
            "Worker",
            "Now (5m)",
            "1 hour",
            "Device says",
            "Temp",
            "Fan",
            "Reject",
            "Last share",
            "Difficulty",
        ] {
            assert!(text.contains(column), "{column}");
        }
        assert!(text.contains(&rows[0].label));
        assert!(text.contains("2.44%"));
        assert!(text.contains("5s ago"));
        assert!(text.contains("Tab  Overview"));
        assert_eq!(format_difficulty(Some(4096.0)), "4.10K");
        assert_eq!(format_difficulty(Some(512.0)), "512");
        assert_eq!(format_difficulty(None), "—");
        assert_eq!(ago(Some(250)), "4m ago");
    }

    #[test]
    fn a_start_difficulty_is_the_matching_share_target() {
        assert_eq!(
            difficulty_target(4096).unwrap(),
            compact_target(0x1b0ffff0).unwrap()
        );
        assert_eq!(
            difficulty_target(1).unwrap(),
            compact_target(0x1d00ffff).unwrap()
        );
        let fast = difficulty_target(65_536).unwrap();
        assert!(super::super::telemetry::expected_hashes(&fast) > 2f64.powi(47));
        assert!(difficulty_target(0).is_err());
        assert!(difficulty_target(u64::MAX).is_err());
    }

    #[test]
    fn the_overview_records_the_best_share_and_recent_blocks() {
        let mut stats = ServerStats::default();
        assert_eq!(
            records_line(&stats),
            "Best share none yet · Recent blocks none yet"
        );
        stats.best_share = Some((2_500_000.0, "rig1 #3".into()));
        for (height, result) in [(327_034, Some("accepted")), (327_035, None)] {
            stats
                .recent_blocks
                .push_back(super::super::server::FoundBlock {
                    height,
                    hash: "00".repeat(32),
                    worker: "rig1 #3".into(),
                    found: Instant::now(),
                    result,
                });
        }
        let line = records_line(&stats);
        assert!(line.starts_with("Best share 2.50M by rig1 #3"), "{line}");
        assert!(
            line.contains("#327035 rig1 #3 waiting") && line.contains("#327034 rig1 #3 accepted"),
            "{line}"
        );
        assert!(line.find("#327035").unwrap() < line.find("#327034").unwrap());
    }

    #[test]
    fn devices_are_told_this_computers_network_address() {
        let lan = crate::reach::Interfaces {
            local: Some("192.168.0.160".parse().unwrap()),
            tailscale: None,
        };
        assert_eq!(
            device_hint(
                Some("0.0.0.0:3336".parse().unwrap()),
                Some("0.0.0.0:3333".parse().unwrap()),
                lan
            ),
            "Point devices at: SV1 stratum+tcp://192.168.0.160:3333 · SV2 192.168.0.160:3336 · i  Connection info"
        );
        // Explicit listeners are shown as configured.
        assert_eq!(
            device_hint(Some("127.0.0.1:3336".parse().unwrap()), None, lan),
            "Point devices at: SV2 127.0.0.1:3336 · i  Connection info"
        );
        // With no network, only this computer can connect.
        assert_eq!(
            device_hint(
                Some("0.0.0.0:3336".parse().unwrap()),
                None,
                crate::reach::Interfaces::default()
            ),
            "Point devices at: SV2 127.0.0.1:3336 · i  Connection info"
        );
        // Pool mode has no SV2 listener of its own.
        assert_eq!(
            device_hint(None, Some("0.0.0.0:3333".parse().unwrap()), lan),
            "Point devices at: SV1 stratum+tcp://192.168.0.160:3333 · i  Connection info"
        );
    }

    #[test]
    fn connection_info_lists_sv1_and_sv2_lines_and_what_to_type() {
        use crate::reach::{Interfaces, Place};
        let local = Some("192.168.0.160".parse().unwrap());
        let both = Interfaces {
            local,
            tailscale: Some("100.101.102.103".parse().unwrap()),
        };
        let lines = connect_lines(
            Some("0.0.0.0:3336".parse().unwrap()),
            Some("0.0.0.0:3333".parse().unwrap()),
            Some("KEY"),
            both,
        );
        let urls: Vec<_> = lines
            .iter()
            .map(|line| (line.place, line.url.as_str()))
            .collect();
        assert_eq!(
            urls,
            [
                (Place::LocalNetwork, "stratum+tcp://192.168.0.160:3333"),
                (Place::Tailscale, "stratum+tcp://100.101.102.103:3333"),
                (Place::LocalNetwork, "stratum2+tcp://192.168.0.160:3336/KEY"),
                (Place::Tailscale, "stratum2+tcp://100.101.102.103:3336/KEY"),
            ]
        );
        assert_eq!(
            connect_json(&lines)[3],
            serde_json::json!({"place": "Tailscale", "protocol": "SV2", "url": "stratum2+tcp://100.101.102.103:3336/KEY"})
        );
        // What another Pickaxe pastes into Join a pool is understood there.
        assert_eq!(
            super::super::split_pool_address(&lines[2].url).unwrap(),
            ("192.168.0.160:3336".into(), Some("KEY".into()))
        );
        let public = ConnectPage {
            lines,
            templates: Vec::new(),
            key: None,
            mode: ServeMode::Public,
            job_declaration: false,
            note: None,
        };
        let text = connect_text(&public);
        assert!(!text.contains("Miners' own templates"), "{text}");
        // A pool accepting Job Declaration says where it goes.
        let accepting = connect_text(&ConnectPage {
            job_declaration: true,
            lines: connect_lines(
                Some("0.0.0.0:3336".parse().unwrap()),
                None,
                Some("KEY"),
                both,
            ),
            templates: Vec::new(),
            key: None,
            mode: ServeMode::Public,
            note: None,
        });
        assert!(
            accepting.contains("Miners' own templates: a Job Declaration client"),
            "{accepting}"
        );
        assert!(text.contains("Most ASICs speak SV1"), "{text}");
        assert!(
            text.contains("  1  your network   stratum+tcp://192.168.0.160:3333"),
            "{text}"
        );
        assert!(
            text.contains("  4  Tailscale      stratum2+tcp://100.101.102.103:3336/KEY"),
            "{text}"
        );
        assert!(
            text.contains("Username: the miner's own BCH address"),
            "{text}"
        );
        assert!(text.contains("1-4  Copy a line"), "{text}");
        assert!(!text.contains("Tailscale puts computers"), "{text}");
        // Solo on the local network only: any name, and Tailscale is offered.
        let solo = ConnectPage {
            lines: connect_lines(
                None,
                Some("0.0.0.0:3333".parse().unwrap()),
                None,
                Interfaces {
                    local,
                    tailscale: None,
                },
            ),
            templates: Vec::new(),
            key: None,
            mode: ServeMode::Solo,
            job_declaration: false,
            note: Some("Copied stratum+tcp://192.168.0.160:3333".into()),
        };
        let text = connect_text(&solo);
        assert!(text.contains("Username: any name for the device"), "{text}");
        assert!(text.contains("Tailscale puts computers"), "{text}");
        assert!(text.contains("with Join a"), "{text}");
        assert!(text.contains("1  Copy a line"), "{text}");
        assert!(
            text.ends_with("Copied stratum+tcp://192.168.0.160:3333"),
            "{text}"
        );
        // Joining a pool: this computer is the device side.
        let join = ConnectPage {
            mode: ServeMode::JoinPool,
            note: None,
            ..solo
        };
        let text = connect_text(&join);
        assert!(text.contains("mines at the pool for you"), "{text}");
        assert!(!text.contains("with Join a"), "{text}");
        // With Job Declaration this node builds the blocks.
        let declaring = connect_text(&ConnectPage {
            job_declaration: true,
            note: None,
            ..join
        });
        assert!(
            declaring.contains("with your node's templates (Job Declaration)"),
            "{declaring}"
        );
        assert!(
            declaring.contains("Merge-mined tokens: on while your templates are mined"),
            "{declaring}"
        );
        assert!(
            !declaring.contains("the pool builds the blocks"),
            "{declaring}"
        );
        // A token instead of BCH.
        let token = connect_text(&ConnectPage {
            lines: Vec::new(),
            templates: Vec::new(),
            key: None,
            mode: ServeMode::Token("Pickaxe ASIC test token"),
            job_declaration: false,
            note: None,
        });
        assert!(
            token.contains("Devices here mine Pickaxe ASIC test token instead of BCH"),
            "{token}"
        );
        assert!(!token.contains("Every block pays"), "{token}");
        // A loopback listener: only this computer.
        let local_only = ConnectPage {
            lines: connect_lines(
                Some("127.0.0.1:3336".parse().unwrap()),
                None,
                Some("KEY"),
                both,
            ),
            templates: Vec::new(),
            key: None,
            mode: ServeMode::Solo,
            job_declaration: false,
            note: None,
        };
        let text = connect_text(&local_only);
        assert!(
            text.contains("this computer  stratum2+tcp://127.0.0.1:3336/KEY"),
            "{text}"
        );
        assert!(text.contains("Only programs on this computer"), "{text}");
    }

    // What: at a pool, --merge-test-token is refused without
    // --job-declaration (the pool builds the blocks there), before anything
    // is opened.
    // Look here if: the merge-mining rule at a pool changes.
    #[test]
    fn merge_mining_at_a_pool_needs_job_declaration() {
        let config = RuntimeConfig {
            network: crate::config::MiningNetwork::Chipnet,
            payout_address: "bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp".into(),
            ..RuntimeConfig::default()
        };
        let mut encoded = vec![1, 0];
        encoded.extend([7u8; 32]);
        let key = stratum_core::bitcoin::base58::encode_check(&encoded);
        let address = format!("stratum2+tcp://127.0.0.1:9/{key}");
        let crate::cli::Cli {
            command: Some(crate::cli::Commands::StratumV2 { command: action }),
            ..
        } = <crate::cli::Cli as clap::Parser>::try_parse_from([
            "pickaxe",
            "stratum-v2",
            "serve",
            "--sv1-listen",
            "127.0.0.1:0",
            "--upstream",
            &address,
            "--merge-test-token",
            "1000",
        ])
        .unwrap()
        else {
            panic!("not a serve command")
        };
        let dir = super::super::journal::TestDirectory::new();
        let error = run(
            action,
            &config,
            &dir.0.join("chipnet.json"),
            true,
            true,
            None,
        )
        .unwrap_err();
        assert!(error.contains("needs --job-declaration"), "{error}");
    }

    #[test]
    fn p2pool_jd_bare_payout_from_setup_gets_a_share_owner_for_both_networks() {
        for network in [
            crate::config::MiningNetwork::Mainnet,
            crate::config::MiningNetwork::Chipnet,
        ] {
            let payout = crate::tx::cashaddr_with_version(0, &[0x29; 20], network);
            let share = crate::tx::p2pool_share_address(&payout).unwrap();
            let identity = p2pool_jd_identity(network, &payout).unwrap();
            assert_eq!(
                identity.split_once(",p2p="),
                Some((payout.as_str(), share.as_str()))
            );
            assert_eq!(p2pool_jd_identity(network, &identity).unwrap(), identity);
            let other_network = if network == crate::config::MiningNetwork::Mainnet {
                crate::config::MiningNetwork::Chipnet
            } else {
                crate::config::MiningNetwork::Mainnet
            };
            assert!(p2pool_jd_identity(other_network, &payout).is_err());
            assert!(p2pool_jd_identity(network, &format!("{payout},p2p=")).is_err());
            assert!(p2pool_jd_identity(network, "named-worker").is_err());
        }
    }

    #[test]
    fn pool_mode_reads_the_pool_key_and_defaults_its_identity_to_the_payout() {
        let mut config = RuntimeConfig {
            network: crate::config::MiningNetwork::Chipnet,
            ..RuntimeConfig::default()
        };
        let mut encoded = vec![1, 0];
        encoded.extend([7u8; 32]);
        let key = stratum_core::bitcoin::base58::encode_check(&encoded);
        let one = |address: &str, key: &str, user: Option<&str>| {
            pool_upstreams(
                &config,
                &[address.to_owned()],
                &[key.to_owned()],
                user,
                None,
            )
            .map(|mut pools| pools.remove(0))
        };
        // A worker name for an account pool.
        let pool = one(" pool.example:3336 ", &key, Some("me.rig1")).unwrap();
        assert_eq!(pool.address, "pool.example:3336");
        assert_eq!(pool.authority, [7u8; 32]);
        assert_eq!(pool.identity, "me.rig1");
        assert!(pool.remote);
        assert_eq!(pool.start_difficulty, None);
        // Without one, a solo pool's identity is the payout address, which
        // must be valid for the network.
        assert!(one("pool.example:3336", &key, None).is_err());
        config.payout_address = "bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp".into();
        let one = |address: &str, key: &str, user: Option<&str>| {
            pool_upstreams(
                &config,
                &[address.to_owned()],
                &[key.to_owned()],
                user,
                None,
            )
            .map(|mut pools| pools.remove(0))
        };
        assert_eq!(
            one("pool.example:3336", &key, None).unwrap().identity,
            config.payout_address
        );
        // Malformed input fails before any connection.
        assert!(one("pool.example", &key, None).is_err());
        assert!(one("pool.example:3336", "not-a-key", None).is_err());
        assert!(one("pool.example:3336", &key, Some("a\nb")).is_err());
        assert!(one("pool.example:3336", &key, Some("a,max-coinbase=500")).is_ok());
        assert_eq!(
            one("pool.example:3336", &key, Some("a,max-coinbase=499")).err(),
            Some(format!(
                "--upstream-user: {}",
                super::super::coinbase_limit::OPTION_ERROR
            ))
        );
        let mut wrong_version = vec![2, 0];
        wrong_version.extend([7u8; 32]);
        let wrong = stratum_core::bitcoin::base58::encode_check(&wrong_version);
        assert!(one("pool.example:3336", &wrong, None).is_err());
        // The key may come in the address, as pools publish it.
        let embedded = pool_upstreams(
            &config,
            &[format!("stratum2+tcp://pool.example:3336/{key}")],
            &[],
            None,
            None,
        )
        .unwrap();
        assert_eq!(embedded[0].address, "pool.example:3336");
        assert_eq!(embedded[0].authority, [7u8; 32]);
        // Given in both places, the keys must agree; given nowhere, it is
        // missing; an SV1 pool is refused.
        assert!(pool_upstreams(
            &config,
            &[format!("pool.example:3336/{key}")],
            std::slice::from_ref(&wrong),
            None,
            None
        )
        .is_err());
        assert!(pool_upstreams(&config, &["pool.example:3336".into()], &[], None, None).is_err());
        assert!(one("stratum+tcp://pool.example:3333", &key, None).is_err());
        // Backups: one key per pool, in order, sharing the identity, each
        // with the same start difficulty for translated devices.
        let pools = pool_upstreams(
            &config,
            &["a.example:3336".into(), "b.example:3336".into()],
            &[key.clone(), key.clone()],
            Some("me"),
            Some(200_000),
        )
        .unwrap();
        assert_eq!(
            pools
                .iter()
                .map(|pool| pool.address.as_str())
                .collect::<Vec<_>>(),
            ["a.example:3336", "b.example:3336"]
        );
        assert!(pools.iter().all(|pool| pool.identity == "me"));
        assert!(pools
            .iter()
            .all(|pool| pool.start_difficulty == Some(200_000)));
        // The first of two is the one devices come back to; one pool
        // prefers none.
        let mut both = pools.clone();
        prefer_first_upstream(&mut both);
        let primary = both[0].primary.clone().expect("the first is preferred");
        assert!(both[0].prefer.is_none());
        assert!(both[1].primary.is_none());
        assert!(both[1]
            .prefer
            .as_ref()
            .is_some_and(|prefer| Arc::ptr_eq(prefer, &primary)));
        let mut alone = pools[..1].to_vec();
        prefer_first_upstream(&mut alone);
        assert!(alone[0].primary.is_none() && alone[0].prefer.is_none());
        assert!(pool_upstreams(
            &config,
            &["a.example:3336".into(), "b.example:3336".into()],
            &[key],
            Some("me"),
            None,
        )
        .is_err());
    }

    #[test]
    fn saved_status_shows_the_same_workers_read_only() {
        use super::super::{device_api::DeviceReport, telemetry::ShareEvent};
        use ratatui::{backend::TestBackend, Terminal};
        let start = Instant::now();
        let mut stats = ServerStats::default();
        let id = stats
            .device_stats
            .connect("127.0.0.1:1000".parse().unwrap(), true, start);
        let mut target = [0xff; 32];
        target[26..32].fill(0);
        stats.device_stats.share(
            id,
            ShareEvent::Accepted(target),
            false,
            start + Duration::from_secs(1),
        );
        stats.device_stats.set_report(
            id,
            Some(DeviceReport {
                hashrate: Some(4.0e12),
                temperature_c: Some(61.0),
                fan: Some("40%".into()),
                model: Some("Avalonminer AvalonNano3s".into()),
                ..DeviceReport::default()
            }),
        );
        stats.template_ready = true;
        stats.height = Some(326930);
        stats.shares_accepted = 1;
        // The records a service's watch view shows too.
        stats.best_share = Some((5000.0, "rig1 #1".into()));
        stats
            .recent_blocks
            .push_back(super::super::server::FoundBlock {
                height: 326930,
                hash: "00".repeat(32),
                worker: "rig1 #1".into(),
                found: start,
                result: Some("accepted"),
            });
        let devices = stats
            .device_stats
            .snapshots(start + Duration::from_secs(40));
        let status = status_json(
            "chipnet",
            None,
            Some("Bitcoin Cash Node 29.1.0"),
            &stats,
            BchDonation::default(),
            &devices,
        );
        let dir = super::super::journal::TestDirectory::new();
        let path = status_path(&dir.0.join("chipnet.json"));
        write_status(&path, &status).unwrap();
        write_status(&path, &status).unwrap();
        // Replaced whole each time, with no temporary file left behind.
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        let saved: WatchStatus = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let updated = saved.updated;
        assert_eq!(
            saved.rows(updated),
            devices.iter().map(WorkerLine::from).collect::<Vec<_>>()
        );
        let header = saved.header(updated);
        for part in [
            "chipnet",
            "Node Ready (Bitcoin Cash Node 29.1.0)",
            "Height 326930",
            "Live",
            "1 of 1 workers",
            "Best share 5.00K by rig1 #1",
            "#326930 rig1 #1 accepted",
        ] {
            assert!(header.contains(part), "{part}");
        }
        assert!(saved.header(updated + 60).contains("Server not updating"));
        assert!(!header.contains("Job Declaration"), "{header}");
        // The donation and its measured share stay in Advanced settings.
        assert!(!header.contains("onation"), "{header}");
        assert!(!header.contains("of work"), "{header}");
        stats.work = super::super::server::WorkSplit {
            personal: 199.0,
            donation: 1.0,
            fee: 0.0,
        };
        let measured: WatchStatus = serde_json::from_value(status_json(
            "chipnet",
            None,
            Some("Bitcoin Cash Node 29.1.0"),
            &stats,
            BchDonation::default(),
            &devices,
        ))
        .unwrap();
        let header = measured.header(measured.updated);
        assert!(!header.contains("of work so far"), "{header}");
        // In pool mode the measured share is the work the pool acknowledged,
        // beside the whole setting, which is all work there.
        stats.pool_work = super::super::server::WorkSplit {
            personal: 197.0,
            donation: 3.0,
            fee: 0.0,
        };
        let pool: WatchStatus = serde_json::from_value(status_json(
            "chipnet",
            Some("pool.example:3336"),
            None,
            &stats,
            BchDonation::default(),
            &devices,
        ))
        .unwrap();
        let header = pool.header(pool.updated);
        assert!(!header.contains("onation"), "{header}");
        // Job Declaration's lines, as the client and as a pool.
        stats.jd_client = Some(super::super::jd::client::JdClientSummary {
            state: "active",
            mode: "full-template",
            custom_jobs: 12,
            refused: 1,
            fallbacks: 2,
            ..Default::default()
        });
        stats.jd_server = Some(server::JdServerStats {
            clients: 3,
            custom_jobs: 5,
            refused: 0,
            blocks: 1,
            ..Default::default()
        });
        let status = status_json(
            "chipnet",
            Some("pool.example:3336"),
            None,
            &stats,
            BchDonation::default(),
            &devices,
        );
        let saved: WatchStatus = serde_json::from_str(&status.to_string()).unwrap();
        let header = saved.header(saved.updated);
        assert!(
            header.contains(
                "Job Declaration (full-template): active · 12 custom jobs · 1 refused · 2 \
                 fallbacks"
            ),
            "{header}"
        );
        assert!(
            header.contains("Job Declaration clients 3 · 5 custom jobs · 0 refused · 1 blocks"),
            "{header}"
        );
        // Share ages count on from the save (this status's own: a second
        // may have passed since the first save above).
        assert_eq!(
            saved.rows(saved.updated + 10)[0].last_share_seconds,
            devices[0].last_share_seconds.map(|s| s + 10)
        );
        let mut terminal = Terminal::new(TestBackend::new(180, 20)).unwrap();
        terminal
            .draw(|f| {
                render_workers(
                    f,
                    &header,
                    &saved.rows(updated),
                    &mut TableState::default(),
                    WATCH_FOOTER,
                    &[],
                )
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains(&devices[0].label));
        assert!(text.contains("61 °C"));
        assert!(text.contains("q  Quit"));
        assert!(!text.contains("Stop server"));
    }

    #[test]
    fn donation_shows_its_parts_and_changes_only_in_advanced_settings() {
        use ratatui::{backend::TestBackend, Terminal};
        assert_eq!(
            donation_summary(BchDonation::default()),
            "1.00% (0.34% of work · 0.67% of block rewards and token wins)"
        );
        let two: BchDonation = "2".parse().unwrap();
        assert_eq!(
            donation_summary(two),
            "2.00% (0.67% of work · 1.34% of block rewards and token wins)"
        );
        let mut terminal = Terminal::new(TestBackend::new(100, 34)).unwrap();
        terminal
            .draw(|f| {
                render_advanced(
                    f,
                    Some((BchDonation::default(), Some("1.5".parse().unwrap()))),
                    Some("Could not save donation"),
                    &started_text(&Started {
                        sv2: Some("0.0.0.0:3336".parse().unwrap()),
                        sv1: Some("0.0.0.0:3338".parse().unwrap()),
                        templates: Some("0.0.0.0:48442".parse().unwrap()),
                        start_difficulty: 65_536,
                        join_start_difficulty: None,
                        pool_tag: "/MyPool/".into(),
                        pools: None,
                        custom_user: false,
                        fee: Some((
                            crate::donation::bch::PoolFee {
                                rate: "1.5".parse().unwrap(),
                                mode: crate::donation::bch::FeeMode::Coinbase,
                            },
                            false,
                        )),
                        job_declaration: Some(crate::stratum_v2::jd::AcceptJd::Both),
                        fallbacks: None,
                        declaring: None,
                        token: None,
                        host: None,
                    }),
                )
            })
            .unwrap();
        let text: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("Advanced settings"));
        assert!(text.contains("Donation  1.50% · restart to apply"));
        // No explanation of the donation, only the setting.
        assert!(!text.contains("of mining work and"), "{text}");
        assert!(!text.contains("Validated work"), "{text}");
        assert!(text.contains("Could not save donation"));
        // The start values, read-only, never an address.
        for expected in [
            "restart to apply",
            "SV1 0.0.0.0:3338",
            "Templates 0.0.0.0:48442",
            "65,536",
            "/MyPool/",
            "1.50% from",
            "to another address",
            "Miners' own templates  Full-Template and Coinbase-only",
        ] {
            assert!(text.contains(expected), "{expected}: {text}");
        }
        // Unopened, the page names the donation but not its rate.
        let mut closed = Terminal::new(TestBackend::new(100, 12)).unwrap();
        closed
            .draw(|f| render_advanced(f, None, None, "Set at start"))
            .unwrap();
        let text: String = closed
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(text.contains("▸ Donation  d"), "{text}");
        assert!(!text.contains("Show"), "{text}");
        assert!(!text.contains('%'), "{text}");
        assert!(!text.contains("Validated work"), "{text}");
        let joined = started_text(&Started {
            sv2: None,
            sv1: Some("0.0.0.0:3333".parse().unwrap()),
            templates: None,
            start_difficulty: 4096,
            join_start_difficulty: None,
            pool_tag: String::new(),
            pools: Some("pool.example:3336 → b1.example:3336".into()),
            custom_user: true,
            fee: None,
            job_declaration: None,
            fallbacks: None,
            declaring: Some(crate::cli::JobDeclarationMode::Coinbase),
            token: None,
            host: None,
        });
        assert!(joined.contains("pool.example:3336 → b1.example:3336 (in failover order)"));
        // A launcher's host fee: paid in solo, else not used; no line
        // without one.
        assert!(!joined.contains("Host fee"));
        let host = "bchtest:qrzq5f9ltv70u4su7d40agd4nlnp8qlgqcma6x2tvp";
        let hosted = |shown| {
            started_text(&Started {
                sv2: Some("0.0.0.0:3336".parse().unwrap()),
                sv1: None,
                templates: None,
                start_difficulty: 4096,
                join_start_difficulty: None,
                pool_tag: String::new(),
                pools: None,
                custom_user: false,
                fee: None,
                job_declaration: None,
                fallbacks: None,
                declaring: None,
                token: None,
                host: Some(shown),
            })
        };
        assert!(hosted(crate::donation::host::HostShown::Used {
            bps: 250,
            address: host.into(),
        })
        .contains(&format!("Host fee  2.5% · {host}\n")));
        assert!(hosted(crate::donation::host::HostShown::NotUsed)
            .contains("Host fee  not used in this mode\n"));
        assert!(joined.contains("username: your own"));
        assert!(!joined.contains("Start difficulty"));
        // A configured start difficulty is the difficulty translated devices
        // start at: the rate this server declares derives from it and the
        // pool's first target is clamped to it, then the pool varies it.
        let started = started_text(&Started {
            join_start_difficulty: Some(200_000),
            ..Started {
                sv2: None,
                sv1: Some("0.0.0.0:3333".parse().unwrap()),
                templates: None,
                start_difficulty: 4096,
                join_start_difficulty: None,
                pool_tag: String::new(),
                pools: Some("pool.example:3336 → b1.example:3336".into()),
                custom_user: true,
                fee: None,
                job_declaration: None,
                fallbacks: None,
                declaring: None,
                token: None,
                host: None,
            }
        });
        assert!(
            started.contains("Start difficulty  200,000; the pool then moves each device"),
            "{started}"
        );
        assert!(started.contains("pool.example:3336 → b1.example:3336 (in failover order)"));
        // Join a pool with the node's own templates says so.
        assert!(joined.contains(
            "Your templates  Coinbase-only Job Declaration at the first pool, from your node"
        ));
        // Solo mining names its fallback pools.
        let solo = started_text(&Started {
            sv2: Some("0.0.0.0:3336".parse().unwrap()),
            sv1: Some("0.0.0.0:3333".parse().unwrap()),
            templates: None,
            start_difficulty: 4096,
            join_start_difficulty: None,
            pool_tag: String::new(),
            pools: None,
            custom_user: false,
            fee: None,
            job_declaration: None,
            fallbacks: Some("a.example:3336 → b.example:3336".into()),
            declaring: None,
            token: Some((
                "Pickaxe ASIC test token",
                crate::donation::TokenDonation::from_bps(200),
                crate::donation::TokenDonation::from_bps(150),
            )),
            host: None,
        });
        // A token's donation, apart from the BCH donation.
        assert!(
            solo.contains(
                "Token  Pickaxe ASIC test token instead of BCH; its donation is 2.00% of the \
                 mining work (default 1.50%, can be 0%)"
            ),
            "{solo}"
        );
        assert!(solo.contains(
            "Fallback pools  a.example:3336 → b.example:3336 (in order), while your node gives \
             no work"
        ));
    }

    // What: a donation changed on the server's Advanced page is saved into
    // the profile the server started from, and fails closed when that
    // profile is gone.
    // Look here if: save_donation changes.
    #[test]
    fn a_servers_donation_is_saved_to_its_profile() {
        let dir = super::super::journal::TestDirectory::new();
        let path = dir.0.join("chipnet.json");
        config::SavedConfig {
            network: Some("chipnet".into()),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let mut profiles = config::MiningProfiles::default();
        profiles
            .upsert(
                None,
                "Pool",
                config::SavedConfig {
                    network: Some("chipnet".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        profiles.save(&config::profiles_path(&path)).unwrap();
        let rate: BchDonation = "0.5".parse().unwrap();
        save_donation(&path, Some("pool"), rate).unwrap();
        let saved = config::MiningProfiles::load_optional(&config::profiles_path(&path)).unwrap();
        assert_eq!(saved.profiles[0].settings.bch_donation_bps, Some(rate));
        assert_eq!(
            config::SavedConfig::load(&path).unwrap().bch_donation_bps,
            Some(rate)
        );
        assert!(save_donation(&path, Some("Gone"), rate).is_err());
    }

    // The dashboard's lights: the pool's when joining one, the
    // node's when building templates, drawn as one colored line.
    #[test]
    fn the_dashboard_lights_show_the_pool_and_the_node() {
        use super::super::telemetry::Devices;
        let start = Instant::now();
        let mut devices = Devices::default();
        let stats = ServerStats::default();
        // Joining a pool: no worker yet, then one connected, then refused.
        assert_eq!(
            status_lights(None, true, &stats, &devices.snapshots(start)),
            [(
                "Pool",
                Light::Grey,
                "connects when a worker does".to_string()
            )]
        );
        let worker = devices.connect("127.0.0.1:1000".parse().unwrap(), true, start);
        assert_eq!(
            status_lights(None, true, &stats, &devices.snapshots(start)),
            [(
                "Pool",
                Light::Green,
                "connected · 1 of 1 workers".to_string()
            )]
        );
        devices.close(worker, true, Some("SV2 server unavailable"), start);
        let refused = status_lights(None, true, &stats, &devices.snapshots(start));
        assert_eq!(refused[0].1, Light::Red, "{refused:?}");
        assert_eq!(refused[0].2, "upstream unavailable");
        // Solo: the node's light follows its templates.
        assert_eq!(
            status_lights(None, false, &stats, &[]),
            [(
                "Node",
                Light::Yellow,
                "waiting for the first template".to_string()
            )]
        );
        let failing = ServerStats {
            last_template_error: Some("node unavailable"),
            ..ServerStats::default()
        };
        assert_eq!(status_lights(None, false, &failing, &[])[0].1, Light::Red);
        let ready = ServerStats {
            template_ready: true,
            height: Some(328_500),
            ..ServerStats::default()
        };
        assert_eq!(
            status_lights(None, false, &ready, &[]),
            [(
                "Node",
                Light::Green,
                "templates ready · height 328500".to_string()
            )]
        );
        // The lights go on one line above the page's own text, or one line
        // each when they do not fit together.
        let ready_lights = status_lights(None, false, &ready, &[]);
        let text = with_lights(light_lines(&ready_lights, 80), "Chipnet · Node Ready");
        assert_eq!(text.lines.len(), 2);
        assert_eq!(
            text.lines[0].to_string(),
            "Node ● templates ready · height 328500"
        );
        assert_eq!(with_lights(Vec::new(), "Chipnet").lines.len(), 1);
        let two = [
            ("P2Pool", Light::Green, "v0.0.1-alpha · running".to_string()),
            ("Node", Light::Green, "synced at height 328550".to_string()),
        ];
        assert_eq!(
            light_lines(&two, 80)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            ["P2Pool ● v0.0.1-alpha · running   Node ● synced at height 328550"]
        );
        assert_eq!(
            light_lines(&two, 40)
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>(),
            [
                "P2Pool ● v0.0.1-alpha · running",
                "Node ● synced at height 328550"
            ]
        );
        use ratatui::{backend::TestBackend, Terminal};
        let mut terminal = Terminal::new(TestBackend::new(100, 20)).unwrap();
        terminal
            .draw(|f| {
                render_workers(
                    f,
                    "Chipnet · Node Ready",
                    &[],
                    &mut TableState::default(),
                    SERVE_FOOTER,
                    &status_lights(None, false, &ready, &[]),
                )
            })
            .unwrap();
        let screen: String = terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(screen.contains("Node ● templates ready"), "{screen}");
        assert!(screen.contains("Chipnet · Node Ready"), "{screen}");
    }

    #[test]
    fn device_dashboard_renders_estimates_failures_and_scrolled_sessions() {
        use super::super::telemetry::{Devices, ShareEvent};
        use ratatui::{backend::TestBackend, Terminal};
        let start = Instant::now();
        let mut devices = Devices::default();
        let first = devices.connect("127.0.0.1:1000".parse().unwrap(), true, start);
        let second = devices.connect("127.0.0.1:1001".parse().unwrap(), false, start);
        let mut target = [0; 32];
        target[26] = 1;
        devices.share(first, ShareEvent::Accepted(target), false, start);
        devices.share(second, ShareEvent::Rejected("stale job"), true, start);
        let rows = devices.snapshots(start + Duration::from_secs(60));
        for width in [100, 140] {
            let mut terminal = Terminal::new(TestBackend::new(width, 24)).unwrap();
            terminal
                .draw(|f| {
                    render_dashboard(
                        f,
                        "Pickaxe · BCH ASIC mining",
                        "Chipnet · Node Ready · Donation 1.5%",
                        &rows,
                        0,
                        OVERVIEW_FOOTER,
                        &[],
                    )
                })
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(text.contains(&rows[0].label));
            assert!(text.contains(&rows[1].label));
            assert!(text.contains("Est. 5m"));
            assert!(text.contains("stale job"));
            assert!(text.contains("TH/s"));
            assert!(text.contains("Donation 1.5%"));
            assert!(text.contains("a  Advanced settings"));
            assert!(!text.contains("+/- Donation"));
            assert!(!text.contains("2T/3"));
            terminal
                .draw(|f| {
                    render_dashboard(
                        f,
                        "Pickaxe · BCH ASIC mining",
                        "Chipnet · Node Ready",
                        &rows,
                        1,
                        OVERVIEW_FOOTER,
                        &[],
                    )
                })
                .unwrap();
            let text: String = terminal
                .backend()
                .buffer()
                .content
                .iter()
                .map(|c| c.symbol())
                .collect();
            assert!(!text.contains(&rows[0].label));
            assert!(text.contains(&rows[1].label));
        }
    }

    #[test]
    fn authority_is_reused_and_invalid_files_are_not_replaced() {
        let path =
            std::env::temp_dir().join(format!("pickaxe-sv2-authority-{}", rand::random::<u64>()));
        let first = load_authority(&path).unwrap();
        assert_eq!(load_authority(&path).unwrap(), first);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        fs::write(&path, b"bad").unwrap();
        assert!(load_authority(&path).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"bad");
        fs::remove_file(path).unwrap();
    }

    /// A view in the terminal's place: the frames it was shown, and the
    /// requests it sends, one list a tick.
    #[derive(Default)]
    struct ScriptedView {
        frames: Mutex<Vec<ServerFrame>>,
        script: Mutex<std::collections::VecDeque<Vec<ServerControl>>>,
        /// Stop was asked for before the server took requests.
        stop: AtomicBool,
    }

    impl ServerView for ScriptedView {
        fn show(&self, frame: ServerFrame) {
            self.frames.lock().unwrap().push(frame);
        }

        fn controls(&self) -> Vec<ServerControl> {
            self.script.lock().unwrap().pop_front().unwrap_or_default()
        }

        fn stop_requested(&self) -> bool {
            self.stop.load(Ordering::Relaxed)
        }
    }

    /// Pool mode with device listeners on loopback ports the system picks:
    /// no node and no device; `extra` adds the flags under test.
    fn pool_serve_with(extra: &[&str]) -> (StratumV2Command, RuntimeConfig) {
        let config = RuntimeConfig {
            network: crate::config::MiningNetwork::Chipnet,
            payout_address: crate::config::CHIPNET_DONATION_ADDRESS.into(),
            ..RuntimeConfig::default()
        };
        let mut encoded = vec![1, 0];
        encoded.extend([7u8; 32]);
        let key = stratum_core::bitcoin::base58::encode_check(&encoded);
        let address = format!("stratum2+tcp://127.0.0.1:9/{key}");
        let mut args = vec![
            "pickaxe",
            "stratum-v2",
            "serve",
            "--sv1-listen",
            "127.0.0.1:0",
            "--upstream",
            address.as_str(),
        ];
        args.extend_from_slice(extra);
        let crate::cli::Cli {
            command: Some(crate::cli::Commands::StratumV2 { command: action }),
            ..
        } = <crate::cli::Cli as clap::Parser>::try_parse_from(args).unwrap()
        else {
            panic!("not a serve command")
        };
        (action, config)
    }

    /// Pool mode as the window starts it: the SV1 device port alone.
    fn pool_serve() -> (StratumV2Command, RuntimeConfig) {
        pool_serve_with(&[])
    }

    /// Run a pool-mode server until its first frame, then stop it, and
    /// hand that frame back.
    fn pool_frame(extra: &[&str]) -> crate::stratum_v2::view::ServerFrame {
        let (action, config) = pool_serve_with(extra);
        let dir = super::super::journal::TestDirectory::new();
        let path = dir.0.join("chipnet.json");
        let view = ScriptedView::default();
        view.script.lock().unwrap().extend([
            vec![ServerControl::ReadAddresses],
            Vec::new(),
            vec![ServerControl::Stop],
        ]);
        super::serve(action, &config, &path, false, false, None, Some(&view)).unwrap();
        view.frames.into_inner().unwrap().remove(0)
    }

    // What: a view gets the API of the P2Pool node joined, with the payout
    // whose place its screens show first; a pool that is not P2Pool has none.
    // Look here if: p2pool_screens_api or ServerFrame's p2pool changes.
    #[test]
    fn a_frame_names_the_joined_p2pool_node() {
        assert_eq!(pool_frame(&[]).p2pool, None);
        let joined = pool_frame(&["--p2pool-api", "http://127.0.0.1:46885/"]);
        assert_eq!(
            joined.p2pool,
            Some(P2poolNode {
                api: "http://127.0.0.1:46885".into(),
                own: crate::config::CHIPNET_DONATION_ADDRESS.into(),
            })
        );
    }

    // What: with --upstream, an explicit --listen opens the SV2 door —
    // the started run names an SV2 device address and lists an SV2
    // connect line carrying the authority key — while --upstream alone
    // stays SV1 only and claims no SV2 address at all.
    // Why: the adapter has no node and serves no work of its own, so a
    // door is the only way an SV2 device mines through this computer; the
    // default 3336 must stay unbound there, because this same computer
    // can already run a node whose P2Pool owns that port.
    // Look here if: an --upstream --listen run names no SV2 address, or a
    // plain --upstream run names one.
    #[test]
    fn upstream_with_listen_names_the_sv2_door_and_alone_stays_sv1() {
        let sv1_only = pool_frame(&[]);
        assert!(
            sv1_only
                .devices_hint
                .starts_with("Point devices at: SV1 stratum+tcp://127.0.0.1:"),
            "{}",
            sv1_only.devices_hint
        );
        assert!(
            !sv1_only.devices_hint.contains("SV2"),
            "{}",
            sv1_only.devices_hint
        );
        assert!(sv1_only.connect.lines.iter().all(|line| !line.sv2));

        let door = pool_frame(&["--listen", "127.0.0.1:0"]);
        // The hint names the SV2 port bare (the URL with the authority key
        // is on the Connection info page, checked next).
        assert!(
            door.devices_hint.contains("SV2 127.0.0.1:"),
            "{}",
            door.devices_hint
        );
        let sv2: Vec<_> = door.connect.lines.iter().filter(|line| line.sv2).collect();
        assert!(!sv2.is_empty());
        // The door's address carries the authority key, so a device (or
        // another Pickaxe's Join a pool) can pin it.
        assert!(
            sv2.iter().all(|line| {
                let Some((address, key)) = line
                    .url
                    .strip_prefix("stratum2+tcp://")
                    .and_then(|rest| rest.split_once('/'))
                else {
                    return false;
                };
                address.starts_with("127.0.0.1:") && !key.is_empty()
            }),
            "{sv2:?}"
        );
    }

    /// A view that knocks on the SV2 door the first frame reports, then
    /// stops the server: the door is either accepting while the adapter
    /// runs or it was never kept open.
    struct DoorKnock {
        frames: Mutex<Vec<ServerFrame>>,
        port: std::sync::atomic::AtomicU16,
        answered: AtomicBool,
        ticks: std::sync::atomic::AtomicUsize,
    }

    impl ServerView for DoorKnock {
        fn show(&self, frame: ServerFrame) {
            // The door's port, out of the SV2 connect line's address.
            let port = frame
                .connect
                .lines
                .iter()
                .find(|line| line.sv2)
                .and_then(|line| line.url.strip_prefix("stratum2+tcp://"))
                .and_then(|address| address.split('/').next())
                .and_then(|address| address.rsplit(':').next())
                .and_then(|port| port.parse().ok())
                .unwrap_or(0);
            self.port.store(port, Ordering::Relaxed);
            self.frames.lock().unwrap().push(frame);
        }

        fn controls(&self) -> Vec<ServerControl> {
            if self.ticks.fetch_add(1, Ordering::Relaxed) == 0 {
                let port = self.port.load(Ordering::Relaxed);
                self.answered.store(
                    port != 0 && std::net::TcpStream::connect(("127.0.0.1", port)).is_ok(),
                    Ordering::Relaxed,
                );
                return Vec::new();
            }
            vec![ServerControl::Stop]
        }
    }

    // What: the door an --upstream --listen run opens is listening while
    // the adapter runs: a connection to the port the first frame reports
    // is accepted.
    // Why: the address in the hint is captured the moment the port binds;
    // only the door thread keeps that socket, so a refused connection
    // means the door was never opened and the address is a dead end.
    // Look here if: the adapter names an SV2 port nothing is listening on.
    #[test]
    fn the_sv2_door_is_listening_while_the_adapter_runs() {
        let (action, config) = pool_serve_with(&["--listen", "127.0.0.1:0"]);
        let dir = super::super::journal::TestDirectory::new();
        let path = dir.0.join("chipnet.json");
        let view = DoorKnock {
            frames: Mutex::new(Vec::new()),
            port: std::sync::atomic::AtomicU16::new(0),
            answered: AtomicBool::new(false),
            ticks: std::sync::atomic::AtomicUsize::new(0),
        };
        super::serve(action, &config, &path, false, false, None, Some(&view)).unwrap();
        assert!(
            view.answered.load(Ordering::Relaxed),
            "nothing accepted a connection on the door's port"
        );
        assert_eq!(
            view.frames.into_inner().unwrap().len(),
            2,
            "one frame a tick"
        );
    }

    // The desktop window's hook: a server shown in a view hands it what its
    // pages show each tick, applies its requests as the terminal's keys do
    // (the donation is saved first) and stops on its Stop.
    #[test]
    fn a_view_shows_the_server_and_steers_it() {
        use super::super::view::PanelKey;
        let (action, config) = pool_serve();
        let dir = super::super::journal::TestDirectory::new();
        let path = dir.0.join("chipnet.json");
        let view = ScriptedView::default();
        view.script.lock().unwrap().extend([
            vec![
                ServerControl::Donation { up: true },
                // No such worker: nothing opens, and a key goes nowhere.
                ServerControl::OpenDevice("nobody #1".into()),
                ServerControl::PanelKey(PanelKey::Esc),
                ServerControl::ReadAddresses,
            ],
            Vec::new(),
            vec![ServerControl::Stop],
        ]);
        super::serve(action, &config, &path, false, false, None, Some(&view)).unwrap();
        let frames = view.frames.into_inner().unwrap();
        assert_eq!(frames.len(), 3, "a frame each tick until Stop");
        let first = &frames[0];
        assert_eq!(first.network, crate::config::MiningNetwork::Chipnet);
        assert_eq!(first.mode, ServeMode::JoinPool);
        assert!(first.joining);
        assert_eq!(first.pool.as_deref(), Some("127.0.0.1:9"));
        assert_eq!(first.donation, BchDonation::default());
        assert!(first.devices.is_empty() && first.panel.is_none());
        assert!(
            first.header.contains("0 of 0 workers online"),
            "{}",
            first.header
        );
        assert!(first
            .devices_hint
            .starts_with("Point devices at: SV1 stratum+tcp://127.0.0.1:"));
        assert!(
            !first.header.contains("Connection info"),
            "{}",
            first.header
        );
        assert!(first.overview.contains("Pool 127.0.0.1:9 (SV2, encrypted)"));
        assert_eq!(first.lights.first().map(|light| light.0), Some("Pool"));
        assert!(first.connect.lines.iter().all(|line| !line.sv2));
        assert!(first.connect.lines[0]
            .url
            .starts_with("stratum+tcp://127.0.0.1:"));
        assert!(first.connect.notes.contains("Password: anything"));
        // One step up from the 1% default, saved before the next frame
        // showed it; the running server keeps 1% until a restart.
        let stepped: BchDonation = "1.5".parse().unwrap();
        assert_eq!(frames[1].donation, BchDonation::default());
        assert_eq!(frames[1].next_donation, Some(stepped));
        assert!(frames[1].setting_error.is_none());
        assert_eq!(
            config::SavedConfig::load(&path).unwrap().bch_donation_bps,
            Some(stepped)
        );
        assert!(frames.iter().all(|frame| frame.panel.is_none()));
        // The status file is written as without a view; no frame holds the
        // payout (the pool's identity here).
        assert!(status_path(&path).exists());
        for frame in &frames {
            assert!(!format!("{frame:?}").contains(&config.payout_address));
        }
    }

    // A Stop asked for while the server starts ends it there: closing the
    // window then never waits for the server to take requests.
    #[test]
    fn a_stop_during_startup_ends_the_server_before_it_serves() {
        let (action, config) = pool_serve();
        let dir = super::super::journal::TestDirectory::new();
        let path = dir.0.join("chipnet.json");
        let view = ScriptedView::default();
        view.stop.store(true, Ordering::Relaxed);
        super::serve(action, &config, &path, false, false, None, Some(&view)).unwrap();
        assert!(view.frames.lock().unwrap().is_empty());
        assert!(!status_path(&path).exists(), "it never served");
    }

    // The dashboard header names the server's mode and its
    // fee, in the terminal and in the window (the same `PageText`); joining
    // someone's pool names none.
    #[test]
    fn the_header_names_the_servers_mode_and_fee() {
        let public = |fee: Option<&str>, mode| super::super::payout::PublicPool {
            fee: fee.map(|rate| crate::donation::bch::PoolFee {
                rate: rate.parse().unwrap(),
                mode,
            }),
            address: crate::config::CHIPNET_DONATION_ADDRESS.into(),
        };
        let coinbase = crate::donation::bch::FeeMode::Coinbase;
        assert_eq!(public_pool_suffix(None, "Public Solo Endpoint"), "");
        assert_eq!(
            public_pool_suffix(Some(&public(None, coinbase)), "Public Solo Endpoint"),
            " · Public Solo Endpoint, no fee"
        );
        let stats = super::super::server::ServerStats::default();
        for (mode, pools) in [
            ("Public Solo Endpoint", None),
            (
                "Non-custodial Pool",
                Some("your P2Pool (v0.1.0; each miner under their own address)"),
            ),
            (
                "P2Pool v2",
                Some("your P2Pool (v0.1.0; each miner under their own address)"),
            ),
        ] {
            let suffix = public_pool_suffix(Some(&public(Some("2"), coinbase)), mode);
            let texts = PageText {
                network: "chipnet",
                pools,
                declaring: false,
                node_client: None,
                snapshot: &stats,
                pool_suffix: &suffix,
                sv2: None,
                sv1: None,
                setting_error: None,
                authority: None,
            };
            let named = format!("{mode}, fee 2.00% from coinbase");
            assert!(
                texts.header(&[], "").contains(&named),
                "{}",
                texts.header(&[], "")
            );
            assert!(texts.overview().contains(&named), "{}", texts.overview());
            assert!(!texts.header(&[], "").contains("Public pool"));
        }
        let texts = PageText {
            network: "chipnet",
            pools: Some("pool.example:3336"),
            declaring: false,
            node_client: None,
            snapshot: &stats,
            pool_suffix: "",
            sv2: None,
            sv1: None,
            setting_error: None,
            authority: None,
        };
        assert!(texts
            .header(&[], "")
            .starts_with("chipnet · Pool pool.example:3336 (SV2, encrypted)"));
        // The donation stays in Advanced settings, off both pages.
        assert!(!texts.header(&[], "").contains("Donation"));
        assert!(!texts.overview().contains("onation"));
    }

    // A view's Connection info is the terminal page's, apart from its keys.
    #[test]
    fn a_views_connection_info_matches_the_page() {
        let interfaces = crate::reach::Interfaces {
            local: Some("192.168.0.160".parse().unwrap()),
            tailscale: Some("100.101.102.103".parse().unwrap()),
        };
        let page = ConnectPage {
            lines: connect_lines(
                Some("0.0.0.0:3336".parse().unwrap()),
                Some("0.0.0.0:3333".parse().unwrap()),
                Some("KEY"),
                interfaces,
            ),
            templates: template_lines(Some("0.0.0.0:48442".parse().unwrap()), interfaces),
            key: Some("KEY".into()),
            mode: ServeMode::Solo,
            job_declaration: false,
            note: None,
        };
        let info = ConnectInfo::from(&page);
        let text = connect_text(&page);
        assert_eq!(info.lines, page.lines);
        assert_eq!(info.templates, page.templates);
        assert!(text.contains(&info.notes));
        assert!(info.notes.contains("Username: any name for the device"));
        let config = info.template_config.unwrap();
        assert!(config.contains("public_key = \"KEY\""), "{config}");
        for line in config.lines() {
            assert!(text.contains(&format!("  {line}\n")), "{line}");
        }
        for heading in [
            connect_heading(false),
            connect_heading(true),
            TEMPLATES_HEADING,
        ] {
            assert!(text.contains(&format!("\n{heading}:\n")), "{heading}");
        }
    }
}

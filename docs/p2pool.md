# BCH P2Pool, managed by Pickaxe


Status: `pickaxe p2pool` installs the BCH P2Pool node from P2Pool's own
releases, keeps it updated, runs it with your node and payout, restarts it
when it exits, and shows a light for P2Pool and one for the BCH node.
#### The ASIC setup's P2Pool choice is ready: join a P2Pool node, or
have Pickaxe run your own P2Pool node with your BCH node and mine at it,
with its lights on the ASIC dashboard (see "Mining at it from the ASIC
setup").
#### Pool modes: `stratum-v2 serve --own-p2pool --public` hosts a pool for
other people with P2Pool inside, with your fee, signature and P2Pool
donation in P2Pool's configuration, fallback pools, and nodes without ZMQ
(see "Pool modes").

## The approach

Pickaxe treats P2Pool the way Gupaxx treats Monero's P2Pool: as a separate
program it installs, configures, starts and watches, never as code it
integrates. P2Pool's logic (its share chain, PPLNS window, payouts and
stratum servers) stays P2Pool's; Pickaxe only calls it. A P2Pool change
reaches miners as a new P2Pool release, which Pickaxe installs as it would
any dependency update.

## Installing and updating

Releases come from [CyberAshven/BitcoinCash-p2poolv2](https://github.com/CyberAshven/BitcoinCash-p2poolv2/releases),
pre-releases included (it has published only those so far, and GitHub's
"latest release" skips them). Pickaxe takes the newest release that has this
platform's archive and the `.sha256` file beside it:

| Platform | Archive |
|---|---|
| Windows x86_64 | `p2poolv2_node-x86_64-pc-windows-msvc.zip` |
| Linux x86_64 | `p2poolv2_node-x86_64-unknown-linux-gnu.tar.xz` |
| Linux arm64 | `p2poolv2_node-aarch64-unknown-linux-gnu.tar.xz` |
| macOS Apple Silicon | `p2poolv2_node-aarch64-apple-darwin.tar.xz` |

It downloads both over HTTPS, refuses an archive whose SHA-256 is not the
published one, unpacks it with the system's `tar` (Windows 10 and later,
Linux and macOS have it) into `p2pool/versions/<tag>-<first 12 hex of its
SHA-256>/`, finds `p2poolv2` there and records it in `p2pool/installed.json`
with the version before it. `pickaxe p2pool rollback` goes back to that
version (and again returns).

P2Pool's releases are rebuilt on the same tag (`v0.0.1-alpha`), so a release
counts as new when its tag differs or its archive does: GitHub's digest of
the archive, or its published `.sha256` when the list gives no digest, is
compared with the installed SHA-256. A rebuild unpacks into its own folder,
so the build before it stays to roll back to. Status lines name a build by
its tag and the first 8 hex digits of its SHA-256 (`v0.0.1-alpha build
1a2b3c4d`).

**Automatic updates are on by default**, as Claude updates itself: while
P2Pool runs, newer signed releases are swapped in (see "Live updates"). A
start installs one only when no P2Pool is installed yet. With automatic
updates off (`pickaxe p2pool set --auto-update off`, or `a` on the screen),
the screen says a newer release is available and `u` (or `pickaxe p2pool
update`) installs it; P2Pool restarts on it.

### Signed releases

Only a signed release installs by itself: a first install, an update while
P2Pool runs, and turning auto-update on with a release waiting. A release is
signed when it carries `SHA256SUMS.txt` and its Sigstore bundle
(`SHA256SUMS.txt.sigstore.json`), the bundle verifies against P2Pool's release
workflow (`.github/workflows/release-sign.yml` of
CyberAshven/BitcoinCash-p2poolv2, run on `refs/heads/main` through GitHub
Actions), and the archive's SHA-256 is the entry in the signed sums. A signed
set may also carry `release.json` (store format, minimum Pickaxe), read from
the same signed sums. A signature that is present but does not verify stops
the install.

Unsigned means the release has no such signature files. The check then
proves only that the file is the one published beside its checksum in that
repository, over HTTPS. It does not prove who built it, and `v0.0.1-alpha`'s
Windows archive was built locally rather than by P2Pool's release workflow.
An unsigned release never installs by itself: a first install fails and says
to run `pickaxe p2pool update`, and a newer one stays on offer ("P2Pool TAG is
unsigned; it installs only when you run `pickaxe p2pool update`"). The manual
paths, `pickaxe p2pool update`, `u` on the screen and the window's Update
P2Pool button, still install an unsigned release, after saying it is
unsigned.

### Live updates

A running P2Pool updates in the background. `pickaxe p2pool run`, the
window, `stratum-v2 serve --own-p2pool` and the node's service each run an
update worker beside P2Pool; `pickaxe p2pool run --no-update` runs none.

- **Schedule:** P2Pool is checked as it starts, then every 10 minutes while
  it runs, through Pickaxe's own HTTP client and its proxy setting. When
  GitHub's rate limit asks for a longer wait (common on Tor exits), the next
  check waits that long. Each check reads `p2pool/settings.json` first: with
  auto-update off, or a settings file that does not read, no request is made
  and nothing installs. Turned back on, it checks at the next round. No
  check is made while the running P2Pool does not answer its API (its BCH
  node syncs, or P2Pool is down), since a new version can only be judged
  against one that serves.
- **Download:** only a signed release installs by itself (see "Signed
  releases"). It is downloaded and unpacked into its own version folder
  beside the running one, which keeps serving meanwhile. When the download
  fails (the network drops, the disk fills, the proxy is down), the running
  P2Pool and `installed.json` stay as they were, the status says "P2Pool TAG
  did not download: REASON", and the next check tries again.
- **Swap:** Pickaxe writes the configuration, stops the running P2Pool with
  SIGTERM (and a kill after 10 seconds), starts the new binary and watches its
  API. When the configuration cannot be written (the disk is full), the running
  P2Pool is not stopped.
- **Health:** the new version is healthy once its API answers `/health`
  within 120 seconds of its start. Healthy means the process runs and its API
  answers; its share chain may still be syncing. The status then says
  "Updated P2Pool OLD to NEW".
- **Rollback:** when the API does not answer within 120 seconds, or Pickaxe
  cannot start the new version at all (its configuration or the store move
  failed), Pickaxe goes back to the version that ran before it and says "NEW
  did not start; back on OLD". When going back fails (the disk is full, for
  example), the status says why, and Pickaxe tries again after another 120
  seconds. A version that somebody installed by hand meanwhile comes instead of
  the old one, and the status says "NEW did not start; now on TAG". The new
  build, its tag and SHA-256, is not installed again; a rebuild on the same tag
  is, and so is a newer tag.
- **Share-chain store:** each version keeps its own store. The one in use is
  `p2pool/store-<network>-<chain>.db`, and beside it, as `<store>.previous`,
  lies the one of the version before. A file in each (`pickaxe-build.json`)
  names the build it belongs to, so a Pickaxe that is stopped in the middle
  finds out at its next start whose store is whose. Before another version
  starts, its own store takes its place again when it lies aside. Otherwise the
  store that is there goes aside:
  - With the same store format in the signed `release.json` of both versions it
    goes aside as a copy, and the new version runs on with the store. The
    format alone does not say whether the old version can still open it: a new
    version may add a table to it. The copy shares its large files with the
    store as hard links, so it takes moments and next to no space at first; on
    a file system without them it is a full copy.
  - When the formats differ (a share-chain rule change), the store itself goes
    aside, and the new version syncs a fresh one from its peers. A standalone
    node has no peers, so it starts a new share chain.
  - When either format is unknown, an update by itself counts them as
    different. After an update by hand the new version runs on with the store,
    and a copy goes aside.

  A rollback gives the old version its store back; the new one's goes aside.
  When the store cannot be kept (the disk is full), the old version runs on.
  When that happens at a start, after an update by hand for example, P2Pool
  does not start and the error says why. What lies aside is deleted a day after
  the running version first answered. The update worker does that, so `pickaxe
  p2pool run --no-update` deletes nothing.
- **Going back by hand:** `pickaxe p2pool rollback` takes effect at the next
  start of P2Pool. While the older version's store still lies aside, it gets
  that one, and then the shares since then from its peers; a standalone node
  goes on from where that version stopped. Its day does not end while the
  rollback waits for that start. Once the store is gone, the older version
  runs on the newer one's store, which it may not be able to open, and a copy
  of that goes aside; with another store format it starts with an empty one
  instead. The update worker does not install the version you went back from
  again; `pickaxe p2pool update`, a second `pickaxe p2pool rollback`, or a
  newer or rebuilt release does. When the newer version is withdrawn and the
  older one is the newest release again, the update worker does go back to it.
  `pickaxe p2pool update` keeps the store in the same way at the next start.
  There is one place aside: whoever goes through three versions by hand keeps
  the stores of the last two that ran.
- **Pickaxe first:** a release whose `release.json` asks for a newer Pickaxe
  (`min_pickaxe`) does not install; Pickaxe's own updater is asked to check
  now instead.
- **State:** `p2pool/update-state.json` keeps the swap under way, the build
  that failed and the last sentence. A Pickaxe stopped during a swap judges
  it again when it starts, with a fresh 120 seconds, unless another install
  (by hand, or at start) replaced that version meanwhile; that swap is then
  dropped.
- **Stopping:** stopping Pickaxe waits at most 2 seconds for the update
  worker. A stopped worker starts no download and no swap; a download
  already under way is left to finish or time out, and changes nothing.

The screen shows the last sentence on its "Update" line, `--no-tui` prints
it as an "Update:" line each time it changes, and the ASIC dashboard shows
it beside P2Pool's light once it differs from the one saved at start (until
then, what the check at start found).

## Running

`pickaxe p2pool run --network chipnet --node-rpc https://HOST:PORT --address
bchtest:...` writes `p2pool/<network>.toml` at each start:

- **Node:** `--node-rpc`'s URL. Its login (from the URL, the environment or
  a saved cookie file, as Pickaxe finds it for itself) goes to P2Pool in its
  environment, since P2Pool has no cookie support; it is never written to
  the file.
- **Block notices:** `--node-zmq`, or for a node on this computer
  `zmqpubhashblock` from its `bitcoin.conf`. #### Pool modes: without
  them (`--node-zmq off`, or none found), P2Pool hears of blocks on the
  node's P2P port instead (`node_p2p_address`, see "Pool modes").
- **Payout:** `--address` pays P2Pool's first jobs, before any share exists.
- **SV2 key:** made once in `p2pool/sv2-authority.key` (owner-only), as
  Pickaxe's own pool key is. P2Pool never makes keys; its public key goes in
  the file and the secret in the environment. Devices on this computer reach
  P2Pool at `stratum2+tcp://127.0.0.1:3361/<public key>`, shown on the screen.
- **Ports:** Stratum V2 3361 and the API 46860 on this computer only (P2Pool
  has no Stratum V1 port); P2P 6860 on every interface (on this computer
  only when standalone).
  They differ from P2Pool's defaults so a node run by hand and Pickaxe's
  ASIC server can run beside it.
- **Share chain:** Bitcoin Cash P2Pool uses a single share chain (post-fork
  P2Pool rejects the removed `bch_share_chain` config key, so Pickaxe no
  longer writes it to `p2pool/<network>.toml`). Existing `settings.json`
  files that still contain `share_chain` continue to load cleanly.
- **Peers:** as "Finding other P2Pool servers" below says. With peers
  to dial, P2Pool waits for their share chain before taking miners. With
  none, it starts its own and takes miners at once (it would otherwise wait
  for good).

When P2Pool exits, Pickaxe starts it again after 5, 10, 30, then 60 seconds,
and back to 5 once it ran for a minute. P2Pool exits at start when the node
is not ready; the screen then says why ("the BCH node is not ready: ...").
A newer P2Pool stays up and waits for the node instead; Pickaxe reads the
`bitcoin_node` check of its `/node_status` answer and says why on the screen
("waiting for the BCH node: ...").
Quitting stops P2Pool by ending its process. On Windows P2Pool runs in a job
object that ends with Pickaxe, so it also stops when Pickaxe crashes or is
closed by force, and frees its ports; on Linux and macOS it keeps running
then until stopped.

The secrets reach P2Pool as `P2POOL_STRATUM__SV2_AUTHORITY_SECRET_KEY`,
`P2POOL_BITCOINRPC__USERNAME` and `P2POOL_BITCOINRPC__PASSWORD`: `P2POOL_`
and the key path with `__` between levels, as P2Pool's loader reads them.
(P2Pool's sample config names `P2POOL__STRATUM__...`, which it ignores.)

## The node's service

`stratum-v2 serve --own-p2pool --service` runs P2Pool with the ASIC server
and no screen, for as long as the node that started it runs (see
[What Pickaxe needs from a BCH node](node-requirements.md#the-always-on-p2pool-service)).
It holds `p2pool/owner.lock`, so the window, `pickaxe p2pool run` and a
second service never run a second P2Pool from the same folder; it saves its
status in `p2pool/service-status.json`, which the window shows while the
service runs.

## Finding other P2Pool servers

The owner's names: a **Non-custodial Pool** is a P2Pool running alone on its
own share chain; **P2Pool v2** is one linked with other servers.

P2Pool dials only the `dial_peers` of its configuration: there are no
Bitcoin Cash P2Pool DNS seeds, and a Bitcoin Cash node never asks any. After
its first connection it finds the others itself (libp2p identify and
Kademlia), so one server that answers is enough. Pickaxe gives it that
first contact from three lists (`src/p2pool/peers.rs`):

- **Seeds:** compiled into Pickaxe per network, `SEEDS_MAINNET` (none yet)
  and `SEEDS_CHIPNET` (`/dns4/p2poolv2-chipnet.realbitcoin.cash/tcp/6886`).
  The owner adds seeds as libp2p addresses, `/ip4/A.B.C.D/tcp/PORT`,
  `/ip6/.../tcp/PORT` or a DNS name `/dns4/pool.example.com/tcp/PORT`
  (looked up at each start, so the server can move), without `/p2p/<id>`;
  the next release carries them.
- **Yours:** `pickaxe p2pool set --peer ADDRESS` (repeatable, same forms;
  `--no-peers` forgets them). Always dialed, first.
- **Known:** the servers P2Pool dialed out to, read from its API's
  `GET /peers` (outbound peers only: an inbound peer's address is the port it
  connected from). Kept in `p2pool/peers-<network>.json`: addresses and
  times only, at most 64, each dropped after a week without an answer.

**The check**, as Gupaxx checks its node list: before each start (and on
`pickaxe p2pool peers --check`), one TCP connect to each entry, DNS names
looked up first, 2 s each, 16 at once, 10 s in all. All of your peers are
dialed first, then the seeds and known servers that answered, fastest
first, up to 8 in all. When none answers, all of them are written anyway, so P2Pool keeps
trying them. Nothing is checked on a timer while mining.

**Standalone** (`pickaxe p2pool run --standalone`, the Non-custodial Pool):
no peers dialed, the P2P port on `127.0.0.1` only so discovery cannot link
another server in, and no waiting for a share chain.

**Tor-only:** when the node runs with `-onlynet=onion`, start Pickaxe with
`PICKAXE_P2POOL_ONLYNET=onion` and P2Pool follows it, so it does not show
your IP address. P2Pool then listens on `127.0.0.1` only (Tor forwards
inbound onion streams to it) and its configuration gets `onlynet =
["onion"]` and `tor_control`, which is `127.0.0.1:9051` unless
`PICKAXE_TOR_CONTROL` names another address. When `PICKAXE_PROXY` is set
(`socks5h://127.0.0.1:9050`), it is written as `tor_proxy`; without it,
P2Pool dials through its own onion service once the control port answers.
The control port password, if there is one, goes in `PICKAXE_TOR_PASSWORD`
and reaches P2Pool as `P2POOL_NETWORK__TOR_PASSWORD`, never in the file.
Pickaxe makes no connection to any peer then, so the start check described
below is skipped and the list is your peers, the seeds and the known servers
as they are. Any other value of `PICKAXE_P2POOL_ONLYNET` is refused.

`pickaxe p2pool peers` lists the three lists with each entry's last check;
`pickaxe p2pool status` shows their counts; the screen's Chain line says
"alone (standalone)" or how many peers the start dials, and "no seeds yet"
while the network has none.

## The lights

| | Green | Yellow | Red | Grey |
|---|---|---|---|---|
| P2Pool | its API answers and its SV2 port listens | starting; the node is syncing or gives no block template; the share chain is syncing | it exited; starting again in N s | stopped |
| Node | answers on the network's chain, synced | answers, still syncing | no answer, wants its login, or another chain | not checked yet |

The node light uses the same check as the setup's node list. The screen also
shows the installed version and updates, the share chain and peers, where
devices connect, restarts, and P2Pool's newest log lines. Keys: `p`
P2Pool's screens (below), `u` install an update, `a` automatic updates on or
off, `r` restart P2Pool, `q` quit. `--no-tui` prints each change of either
light instead.

## P2Pool's screens

`p` opens P2Pool's own screens over Pickaxe's:

- on the `pickaxe p2pool run` screen;
- on both pages of the ASIC server's dashboard (Workers and Overview) while
  it runs your own P2Pool (**Run P2Pool**, the Non-custodial Pool, P2Pool v2)
  or mines at a P2Pool node (**Join P2Pool**);
- and `pickaxe p2pool view [--api URL]` opens them alone, for any node.

The desktop window shows them on the **P2Pool** page of its ASIC server,
beside Workers and Overview: the same rows, with tabs, a list of the miners
and Refresh for the mouse. `p` and the keys below work there too. While the
node's P2Pool service runs, the window shows the service's status alone; use
`pickaxe p2pool view` for the screens.

Esc, `p` or `q` comes back to the screen you came from. Ctrl+C keeps its
meaning there: it stops the server, or quits.

The screens are the pool screens of P2Pool's own terminal UI: the
`p2poolv2_tui` crate in P2Pool's repository, its Bitcoin Cash port of
upstream's PDM. Pickaxe uses its views and API types only (the crate without
its `client` feature: ratatui and serde), pinned to a reviewed commit of
P2Pool's `main`, and fills them itself:

| Tab | Shows | Read from |
|---|---|---|
| Overview | the network, share chain tip, pool, node and network hash rate, the last hour's pool hash rate | `/network`, `/chain_info`, `/hashrate?window=3600` |
| Shares | the newest shares with their miner, difficulty, age and uncles | `/shares?num=25` and the live feed |
| Miners | the miners on that node and their workers; Enter, then ↑/↓ and Enter, shows a miner's place in the PPLNS window and its share of the next block | `/miners?page=1`, `/miner?address=` |
| Blocks | the blocks the pool found | `/found_blocks` |
| Peers | the share chain peers and live peer events | `/peers` and the live feed |

Keys: ←/→ (or Tab, or 1 to 5) change the tab, `r` reads again now. Your
payout address's place in the PPLNS window shows first, and Enter on the
Miners tab starts on your row.

Pickaxe reads the routes every 5 s, and follows `/ws` (subscribed to shares
and peers), only while the screens are open, with GETs only: it never
changes the node. A route that fails says why on its own tab (`/peers`, for
one, needs the node's API login when the node has one), and a node on
another network than Pickaxe's is named on the Overview.

Which node:

| Pickaxe | API |
|---|---|
| runs P2Pool (`p2pool run`, `--own-p2pool`) | `http://127.0.0.1:46860`, the node it runs |
| joins a P2Pool node | `--p2pool-api URL`, or **P2Pool API** in the ASIC setup's Advanced section; else the `--p2pool-prepare-api` node's; else port 46884 (P2Pool's sample config) on the pool's host when the login names a share address (`,p2p=`) |
| `p2pool view` | `--api URL`, or `http://127.0.0.1:46860` |

A joined node's API answers from elsewhere only when its operator opens it
(P2Pool binds it to 127.0.0.1 by default; `public_dashboard = true` lets
anyone read the share chain routes).

## Mining at it from the ASIC setup


ASIC mining, **Join a pool**, then **Pool type: P2Pool**. The choices are a
list; Pickaxe never moves devices from one to another by itself.

| Your templates | What runs | You give |
|---|---|---|
| off: join a P2Pool node, which builds the jobs | Pickaxe's server mines at that node over SV2 | its HOST:PORT and authority key |
| your node's: Pickaxe runs your own P2Pool v2 node with it | Pickaxe installs, updates and runs P2Pool as above, linked with other P2Pool servers, and mines at it | your BCH node (and its ZMQ block notices or P2P address) |

- **Payout:** P2Pool pays shares to a key, so the payout must be a P2PKH
  (`q…`) address. The server's identity at P2Pool is
  `<payout>,p2p=<share address>`, the share address made from the payout's
  key (`pickaxe stratum-v2 share-address` prints it). Pickaxe's donation
  channel names the donation key's own share address the same way.
- **Your own P2Pool node:** the setup asks for your BCH node; with ZMQ
  notices off it shows the node's P2P address (see "Pool modes"); Advanced
  has P2Pool's own donation and fallback pools, and the main rows your
  peers. Its
  server command is `pickaxe stratum-v2 serve
  --own-p2pool --sv1-listen 0.0.0.0:3333 ...` with the profile's node,
  notices and payout: it installs or updates P2Pool as `pickaxe p2pool set`
  says, starts it, mines at `stratum2+tcp://127.0.0.1:3361/<its key>`, and
  stops it when the server stops (P2Pool's own job object on Windows).
  Templates and Job Declaration are off: P2Pool builds the jobs, and the
  pool sets the difficulty.
- **Lights:** the ASIC dashboard's top line shows P2Pool's and the node's
  lights (as on the P2Pool screen, with a waiting update noted) for your own
  P2Pool node; the pool's light when joining one (green while a worker
  mines through it, red when the pool refused the last connection); and the
  node's light when the server builds its own templates (solo, and Job
  Declaration with the pool's light beside it).
- **When P2Pool is not green:** devices wait on it, or with
  `--fallback-pool` go to a fallback pool (see "Pool modes"); there is no
  switch to solo. Choose solo mining in the setup to mine solo.
- **Profiles:** saved as joining a pool, with your own P2Pool's settings
  (`p2pool`) beside it; that it is P2Pool, and your own, is also kept in
  `profile-choices.json` beside the profiles.
- Joining a public P2Pool node, your own node's templates can be mined
  there too (Job Declaration, PR #65): see
  [job-declaration.md](job-declaration.md#public-bch-p2pool-with-your-own-bch-node).

## Pool modes

#### Pool modes

| Mode | Who mines | A block pays |
|---|---|---|
| **Solo** | your devices, on your node | you |
| **Public Solo Endpoint** (`serve --public`) | anyone, through your server | the miner who found it |
| **Non-custodial Pool** (`serve --own-p2pool --public --p2pool-standalone`) | anyone, through your server | everyone on your server, by their work: P2Pool runs inside, on its own share chain, alone |
| **P2Pool v2** (`serve --own-p2pool --public`) | the same, linked with other P2Pool servers | everyone on the shared share chain, by their work |
| **Join a pool** | your devices, at someone else's server | as that server pays |

```text
pickaxe stratum-v2 serve --config pool.json --network chipnet \
  --node-rpc http://NODE:48332 --address bchtest:q... \
  --listen 0.0.0.0:3336 --sv1-listen 0.0.0.0:3333 \
  --own-p2pool --public --p2pool-standalone \
  --pool-fee 1 --pool-fee-address bchtest:q... --pool-tag MyPool \
  [--p2pool-donation 1] [--fallback-pool stratum2+tcp://HOST:PORT/KEY ...]
```

- **The door:** miners connect to your server as to a Public Solo Endpoint
  (SV1 3333, SV2 3336 with your server's key, Connection info, the workers
  table, the Device panel). P2Pool's stratum stays on this computer.
- **Each miner under their own identity:** each device's channel at P2Pool
  opens under `<payout>[.worker],p2p=<share address>`, the share address of
  the miner's own key, never yours. SV1 devices get a channel each from the
  adapter; each SV2 connection is relayed to P2Pool on a link of its own,
  each channel under its miner's identity. P2Pool pays shares to a key, so a
  payout that is not P2PKH (`q…`) is refused when the device authorizes, or
  opens its SV2 channel (`p2pkh-payout-required`), with the reason. A `p2p=`
  in the login must be the payout's own share address. An SV1 device's channel
  also names how long a coinbase it reads (`,max-coinbase=`,
  [older ASICs](stratum-v2.md#older-asics-and-long-coinbases)); a miner can
  name it in the login instead.
- **Four cuts, never mixed:** the Pickaxe donation (yours to pay, as the one
  running Pickaxe: your donation setting, or a miner's `,donation=` when
  higher, never both and never lower, a typed `,pickaxe-donation=0`
  included), mined as work on a second channel under the donation key's
  share address, for SV1 devices (the adapter) and SV2 devices (the door)
  alike; P2Pool's donation (`--p2pool-donation`, your choice as its
  runner); your fee; the miner keeps the rest. A miner's `,donation=` never
  reaches P2Pool. Another Pickaxe joining through the door donates on its
  own donation channel; the door credits that channel's accepted work over
  the last hour, as a Public Solo Endpoint does (see pool.md, "Fees"), and
  takes only the rest.
- **The door's donation:** for each SV2 device channel the door opens a
  second channel at P2Pool under the donation's identity and gives the
  device that channel's jobs for the donation's share of its accepted work
  (the SV1 adapter's rule), with the pool's extranonce prefix in each job's
  coinbase part; its job ids and shares map back to the channel they came
  from, and verdicts come back under the device's own channel. A device on
  a standard channel (some Bitaxe firmware) is switched the same way: both
  its channels are standard ones, and when P2Pool puts them in a group and
  sends the group extended jobs, the door gives the device each channel's
  own standard job (the merkle root over that channel's extranonce prefix).
  When a device closes its channel, P2Pool closes it, or the connection
  ends, the door closes the donation channel at P2Pool with it (one P2Pool
  opens after its device channel closed is closed as soon as it is open),
  and nothing more goes either way on a closed channel.
- **Extensions through the door:** the door passes a device's
  `RequestExtensions` to P2Pool and P2Pool's answer back. With 0x4C54 granted,
  a coinbase suffix over 65,535 bytes reaches the device in chunks
  (0x07) that carry its own channel and job, whichever of the two P2Pool
  channels they came from, and a standard device's job is built from the whole
  coinbase. With 0x4D4D granted, merge-mining leaves and win proofs name the
  device's own job too.
- **Your settings, in `p2pool/<network>.toml`:**

| Flag | P2Pool's key | Limit |
|---|---|---|
| `--pool-fee`, `--pool-fee-address` (with `--public`) | `fee` (basis points), `fee_address` | at most 10%; paid in the coinbase, so `--pool-fee-mode work` or `both` is refused |
| `--pool-tag` | `pool_signature`, the operator line of the P2Pool coinbase tag | never refused: P2Pool drops spaces and slashes at its ends, cuts it to what the node line leaves (at least 24 characters, 36 beside `BCHN 29.2.1`), and writes `Unknown` for none or for a name with other than letters, digits, spaces, `.`, `_` and `-` |
| `--p2pool-donation PERCENT` | `donation` (basis points) | 0 to 10 in 0.5 steps; default 1, P2Pool's own |
| (always written) | `donation_address`, where P2Pool's donation goes | the project address of the network (`bitcoincash:qq7zv4hntp8rfx55eryvtwu2znhn8j33c5arwcggwq` on mainnet); `--p2pool-donation 0` opts out |
| `--p2pool-standalone` | its own share chain, P2P on this computer, no peers | without it, linked (P2Pool v2), as `p2pool run --standalone` (see "Finding other P2Pool servers") |
| `--node-p2p HOST:PORT` | `node_p2p_address` | see Knuth below |

- **Failover:** `--fallback-pool` works with every `--own-p2pool` mode, by
  the solo fallback's rule: once P2Pool has not been green for 3 s, its
  sessions end and devices go to the first fallback pool that takes them
  (in a pool, each miner under their own payout); they come back after
  P2Pool has been green for 30 s without a break.
- **Knuth and other nodes without ZMQ:** P2Pool connects to the node's P2P
  port as a peer and hears of each block there (`node_p2p_address`):
  `--node-p2p HOST:PORT`, by default the node's host with 8333 (mainnet) or
  48333 (Chipnet) when the node gives no ZMQ notices. P2Pool itself still
  needs BCHN: its startup check refuses a node whose `getblockchaininfo`
  reports no `chain`, or another than BCHN's name for the network, and
  checks BCH's fork block with `getblockhash`; its jobs come from BCHN's
  `getblocktemplate`, which P2Pool's RPC client notes Knuth lacks. Knuth
  needs those in P2Pool (P2Pool's change) before P2Pool runs on it.
- **Profiles:** a profile keeps `p2pool` (donation, standalone, node_p2p)
  beside its ASIC pool or join server, with fallback pools; the setup sets
  them (Run a pool, ASIC, Mode; see [pool.md](pool.md#a-non-custodial-pool-or-p2pool-v2)).

## Commands

| Command | Does |
|---|---|
| `pickaxe p2pool run [--no-update] [--standalone]` | runs P2Pool with the screen (see above); standalone alone on its own share chain |
| `pickaxe p2pool update [--check]` | installs the newest release, or only says whether one is out |
| `pickaxe p2pool rollback` | goes back to the version before |
| `pickaxe p2pool status` | the installed and newest versions, the settings and the peer counts |
| `pickaxe p2pool peers [--check]` | the seeds, your peers and the known ones with their last check; `--check` checks them now |
| `pickaxe p2pool set ...` | `--auto-update on/off`, `--share-chain main/mini`, `--peer ADDRESS`, `--no-peers` |
| `pickaxe p2pool view [--api URL]` | P2Pool's screens for a node (see above); Esc or `q` quits |

## Not in this change

- P2Pool's screens read a node without its API login: a node with one shows
  "needs this node's API login" on the tabs it keeps behind it.
- `v0.0.1-alpha` predates P2Pool's `/miner` API and its template-refresh
  fix; a new release brings them to everyone running it.
- `--node-zmq` takes a host on this computer or the home network, Tailscale
  addresses (100.64.0.0/10) included, but not Tailscale names (`*.ts.net`);
  give such a node's Tailscale address.

## Live check (2026-10-19)

On the operator's Windows PC, in a scratch configuration folder:

- `pickaxe p2pool update` read the release list, downloaded `v0.0.1-alpha`'s
  Windows archive (19.3 MB), found its SHA-256 equal to the published
  `.sha256` and to GitHub's own digest
  (`b744b129…cb25`), unpacked it and found `p2poolv2.exe` one folder down;
  `status` then said up to date.
- `pickaxe p2pool run --network chipnet` with the operator's Start9 BCHN
  (over Tailscale, its login passed in the environment): the node light went
  green ("Bitcoin Cash Node 29.1.0 · synced at height 328496") and P2Pool's
  green ("running · share chain tip 0 · 0 peers": its own new mini chain);
  its API answered on 46860.
- The first run found P2Pool ignoring the `P2POOL__...` names from its sample
  config ("missing configuration field bitcoinrpc.username"); the supervisor
  restarted it with backoff and showed that reason. The names were corrected
  as above. It also found a headless line printed each second of the
  countdown; lines are now printed per change.
- Closing Pickaxe by force left P2Pool running and holding its ports; with
  the job object it now ends with Pickaxe.

## Live check: your own P2Pool node from the ASIC server (2026-10-19)


On the operator's Windows PC, with a release build of this branch and the
P2Pool already installed above: `stratum-v2 serve --network chipnet
--own-p2pool --sv1-listen 127.0.0.1:3399` with the Start9 BCHN (login in the
environment), its ZMQ notices and a throwaway Chipnet payout.

- The server started P2Pool `v0.0.1-alpha` (no newer release) and mined at
  it: the dashboard said "Pool your P2Pool node (v0.0.1-alpha)", with the
  lights "P2Pool ● v0.0.1-alpha · running · share chain tip 0 · 0 peers" and
  "Node ● Bitcoin Cash Node 29.1.0 · synced at height 328550".
- A stand-in SV1 device (subscribe and authorize, no hashing) was answered
  at once and got P2Pool's jobs at difficulty 10,000: seven in 45 seconds.
  Its row recorded no refusal, of its channel or the donation's.
- The first build wrapped the two lights at 118 columns and pushed the
  header's last line out; they now go one per line when they do not fit.
- Stopping the server, and closing its terminal, stopped P2Pool and freed
  its ports; the operator's other P2Pool nodes and miner were untouched.

Not shown: shares and a block (P2Pool's share difficulty is beyond a CPU),
and a real ASIC at it.

## Checks

- `p2pool::http`: URLs (ports, IPv6, no logins), chunked and sized bodies,
  short and oversized ones refused, a redirect followed.
- `p2pool::release`: the newest release with this platform's archive and
  checksum (drafts and incomplete releases skipped, pre-releases taken), the
  `.sha256` forms, a real archive installed and rolled back, a swapped
  download and an archive without the binary installing nothing. Ignored
  test, run on 2026-10-19: P2Pool's live release list through Pickaxe's own
  HTTPS client has `v0.0.1-alpha` with the Windows archive and its checksum.
- #### Pool modes: `p2pool::launch` (the operator's fee, donation and
  signature in the TOML and P2Pool's limits; `node_p2p_address` without
  ZMQ), `stratum_v2::door` (two miners reach P2Pool each under their own
  identity, through the SV1 adapter and the SV2 door; an owner-only node
  keeps one identity; failover to a fallback pool and back; an SV2 device
  mines the donation's jobs for its share, its shares reach the right
  channel, and a joining Pickaxe's visible donation is credited; the same
  for a standard channel, with standard jobs of its own or in a group sent
  extended jobs, through the door to a stand-in P2Pool too; a donation
  channel closes at P2Pool with its device channel, when the device leaves
  and when it was opened too late or too small, with nothing more on it),
  `stratum_v2::command` (fee mode work/both and a long signature refused),
  `config` (the profile's P2Pool settings) and `cli`.
- `p2pool::launch`: the configuration (node, ports, chain, store, logs,
  peers and the wait that follows them) with no secret in it, the secrets in
  the environment, the SV2 keys in the form P2Pool parses, the lights from
  P2Pool's log lines and API, a real child process restarted after it exits
  with the reason, and one turning green and stopping on request.
- `p2pool::screen`: both lights, the version and update line, linked or
  alone, where devices connect and the log; the `peers` listing.
- `p2pool::peers`: the dial list (standalone empty, yours first, answering
  before silent, the cap, all of them when nothing answers, DNS names as
  written) against local listeners; the known-peers file (round trip, the
  week, the cap, addresses and times only); learning from `GET /peers`.
- `p2pool::launch`: standalone and linked configurations (listen address,
  peers, wait), the check made once per start, and the supervisor keeping
  the peers P2Pool dialed out to.
- `tui::tests::an_asic_can_join_a_pool_or_a_p2pool_node` and
  `tui::tests::an_asic_can_mine_at_its_own_p2pool_node` (the rows, Start's
  checks, the serve command for each, the profile and its kept choices), and
  `stratum_v2::command::tests::the_dashboard_lights_show_the_pool_and_the_node`.

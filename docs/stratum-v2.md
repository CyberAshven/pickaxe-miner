# BCH Stratum V2 design check

Short design lock for step 1 of [next-steps.md](next-steps.md): Pickaxe serves
Stratum V2 so a miner can point their ASIC at Pickaxe. Chipnet first; mainnet
shares the same code path with a network switch.

## Roles Pickaxe will play

| Role | Purpose |
|---|---|
| **Template Provider client** | Pull full block templates from the miner's own node (BCHN over JSON-RPC) or, from PR #42, from an SV2 Template Provider (`--template-provider`), and keep them fresh. |
| **Mining server** | Serve SV2 mining channels to devices (Bitaxe native SV2 and SV1 via translator). Check shares, submit blocks. |
| **SV1 translator** | Accept Stratum V1 firmware (Avalon Nano and most home ASICs) and translate to the SV2 mining server. Required in this implementation scope. |
| **Job Declaration client** | Mine at a Pickaxe pool with your own node's templates (`--job-declaration`: Full-Template, or `coinbase`); devices fall back to the pool's own jobs when the pool refuses them. See [job-declaration.md](job-declaration.md). |
| **Job Declaration server** | Accept miners' own templates at a public pool (`--accept-job-declaration`: both modes, or `full` or `coinbase`), checking each custom job's coinbase pays the pool's fee and the donation; Full-Template templates are checked by the pool's node, which gets their blocks too. See [job-declaration.md](job-declaration.md). |
| **Template Provider server** | Serve this node's templates to SV2 pools, Job Declaration clients and P2Pool over SV2 Template Distribution (`--tp-listen`), and relay the blocks they find. See [Serving templates to a pool](#serving-templates-to-a-pool-template-distribution). |

GPU CashToken mining stays on its existing path. This work adds an ASIC-facing
SV2 surface; it does not replace the portable GPU product bar.

## Crate choice

Build on the [stratum-mining](https://github.com/stratum-mining/stratum) reference
crates, not a from-scratch protocol:

- Prefer the umbrella **`stratum-core`** (currently **0.6.0** on crates.io),
  which re-exports `binary_sv2`, `codec_sv2`, `framing_sv2`, `mining_sv2`,
  `template_distribution_sv2`, and siblings.
- Focused crates remain an option if a thinner set is needed later.

These dependencies sit behind the Cargo feature **`stratum-v2`**, part of the
default build since #32 (which also uses it for the encrypted link between a
GPU coordinator and its rigs). The browser and portable builds choose their
own features and leave it out.

License note: Pickaxe is **AGPL-3.0-only**. Reference SV2 crates are compatible
in principle; any AGPL bridge dependency is recorded as an open decision below.

## BCH specifics

Templates and jobs must respect Bitcoin Cash consensus, not Bitcoin Core
assumptions baked into some SV2 examples:

- **CTOR**: every template is a **full** template in canonical transaction
  order. Job Declaration (if/when used) must preserve that order; partial or
  reordered templates produce invalid BCH blocks.
- **No segwit / witness commitment**: coinbase and merkle construction omit
  Bitcoin-style witness commitments.
- **ASERT target**: per-block target from ASERT, not Bitcoin's nBits epoch
  schedule alone.
- **CashAddr payouts**: coinbase / payout scripts encode CashAddr (or the
  equivalent locking bytecode), not legacy-only assumptions.
- **Adaptive block size**: template size follows BCH's adaptive block size
  limit, not a fixed 1–4 MB Bitcoin envelope.

## Template sources

#### When a node is required

| Mining mode | Source of BCH block templates | Own BCH node required in setup |
| --- | --- | --- |
| BCH solo / running a BCH pool | Your node | Yes |
| Embedded P2Pool | Your node feeding your P2Pool instance | Yes |
| Joining a public pool or public P2Pool with its jobs | The upstream pool/node | No |
| Joining a pool with Your templates / Job Declaration | Your node; the pool admits the declared work | Yes |

The CLI also accepts an SV2 Template Provider as a full template source, so
RPC itself is not the only possible transport. A Fulcrum address does not
satisfy that requirement: it supplies indexed transactions and UTXOs, not BCH
block templates. The server preflights its configured source before serving
local jobs, and checks the selected network, synchronization and template
validity. Required-own-template modes do not silently adopt pool-selected jobs.

GPU covenant-token mining has a different source requirement. PHOTON and
ELECTRIC can use native BCH RPC or Electrum/Fulcrum. ELECTRIC watches its baton
and pot scripts with a confirmed UTXO scan, subsequent blocks and a mempool
overlay; it needs no node wallet imports or `txindex`. A configured node is
tried first. `--source node` requires that node to work; otherwise an unavailable
node falls back to Fulcrum with the reason shown. A node still validates the
chain behind a Fulcrum service; using a public service removes the requirement
to operate that node yourself, not the underlying dependency.

The setup regression matrix exercises both networks, with and without a node,
across PHOTON, GPU pools, BCH solo, public pools, all four Job Declaration
modes, public P2Pool and embedded P2Pool. It explicitly keeps Fulcrum configured
when refusing a missing BCH node, and checks switching from a public pool back
to solo. Provider regressions separately cover RPC failure, the wrong network,
initial sync, lagging headers and a tip change during template construction.

Protocol references: [BCHN block templates](https://docs.bitcoincashnode.org/doc/json-rpc/getblocktemplate/),
[SV2 Job Declaration](https://stratumprotocol.org/specification/06-job-declaration-protocol/),
and [Electrum indexed-UTXO methods](https://electrum-cash-protocol.readthedocs.io/en/latest/protocol-methods.html#blockchain-scripthash-listunspent).

| Source | Notes |
|---|---|
| **bchn-sv2-bridge** | External AGPL TP for unmodified BCHN over JSON-RPC; tested on mainnet; keeps JD off because unordered JD breaks CTOR. |
| **Own JSON-RPC template client** | Current implementation feeds the mining server from BCHN full `getblocktemplate` / `submitblock`. GBT-light remains pending. |
| **Knuth native TP (future integration)** | Upstream has merged SV2 framing and message building blocks. Those changes do not establish a complete, interoperable template provider. |
| **SV2 Template Providers** | `--template-provider sv2tp://HOST:PORT/KEY` takes templates from another Pickaxe's template server, a node bridge with a Noise shim, or a node with a provider built in (Knuth has the codecs but no listener yet); see [Templates from a provider](#templates-from-a-provider-template-distribution-client). |
| **Pickaxe's own template server** | `serve --tp-listen` hands this node's full templates to SV2 pools and P2Pool, the other direction; see [Serving templates to a pool](#serving-templates-to-a-pool-template-distribution). |

**New blocks over ZMQ** (PR #42 follow-up): the server subscribes to the node's `zmqpubhashblock` and refreshes its template as soon as a block is announced, instead of at its next 250 ms tip check; while notices flow it asks the node's tip every 2 s as a safety net. For a node on this computer the endpoint comes from bitcoin.conf (`zmqpubhashblock=tcp://127.0.0.1:28332`, the network's section first); `--node-zmq tcp://HOST:PORT` names one on this computer or the home network, and `--node-zmq off` turns it off; the setup's Advanced section has the same choice as its "Block notices" row. The dashboard shows `ZMQ connected · N blocks`, or why it is not connected while the server keeps polling.

## Open decision: AGPL bridge vs own TP client

**Initial implementation:** an in-tree full JSON-RPC template provider, pinned
to the source node. GBT-light remains pending; PR #42 adds the Template
Distribution client and server.

**Chipnet test baseline:** use BCHN through the in-tree full-template client.
This keeps deployment to Pickaxe plus the node, without an external bridge.
Knuth remains an integration target; live Knuth testing is deferred until its
native provider is ready for interoperability checks. Upstream
[#534](https://github.com/k-nuth/kth/pull/534) adds plaintext framing and
[#540](https://github.com/k-nuth/kth/pull/540) adds connection-setup messages;
neither is evidence of a complete production template provider.

Revisit the bridge if a production BCHN deployment wants an unmodified-node TP
that already speaks SV2 Template Distribution on the wire without Pickaxe
owning that role.

## Test ladder

1. Reference implementation **CPU mining device** against Pickaxe's mining
   server (no ASIC required).
2. **Chipnet ASIC** (Bitaxe native SV2 preferred) against the same server with
   live templates from a Chipnet node.
3. Exercise the SV1 translator with the owner's existing ASIC firmware on
   Chipnet; verify block acceptance and propagation before mainnet use.

## Implementation checkpoint

PR #38 includes the shared BCH/SV2 and distributed GPU work. The remaining
scope is tracked in [implementation-status.md](implementation-status.md);
the earlier scaffold-only exclusions no longer apply.

The current implementation has reference Noise/framing, setup negotiation,
standard and extended channels, version rolling, unique coinbases, share
verification, node-pinned full-block submission, and an aggregate dashboard.
An optional SV1 listener translates older firmware through the same encrypted
SV2 path using the reference translation library.
The tests include a local TCP CPU miner and an independent block decoder.
CI also builds a pinned, unmodified SRI CPU mining device and checks authority
pinning and two successor blocks on one standard-channel connection against
synthetic BCH templates. It also builds SRI's unmodified translator from the
same source: two SV1 miners behind it mine four blocks on two grouped
extended channels of one connection. Build instructions and the exact source/binary evidence
are in `implementation-status.md`; this does not test a live native SV2 ASIC.
An Avalon Nano 3 has also mined confirmed Chipnet blocks, including a header
matched through two independent public servers. This does not establish native
SV2 firmware compatibility or compatibility with every ASIC; see the evidence
and remaining gates in `implementation-status.md`.

The default native build includes the server (`cargo build --locked`).

Commands (using a local Pickaxe config with the selected network, a valid
payout address, and the operator's node RPC connection):

```text
pickaxe_miner stratum-v2 status
pickaxe_miner stratum-v2 check-node --chipnet --config chipnet.json
pickaxe_miner stratum-v2 serve --chipnet --config chipnet.json
pickaxe_miner stratum-v2 serve --chipnet --config chipnet.json --sv1-listen 127.0.0.1:3333
```

`check-node` is read-only and prints a redacted template summary. `serve`
binds to `127.0.0.1:3336` unless `--listen IP:PORT` selects a LAN interface.
With `--upstream` it binds no SV2 port by default: one of `--listen` and
`--sv1-listen` is required there, and `--listen` opens the SV2 door
([pool mode](#pool-mode-your-devices-at-a-remote-sv2-pool)). With
`--job-declaration` the server builds the jobs from your node, so it binds
`127.0.0.1:3336` or `--listen` as in solo mining, and no door opens.
The dashboard opens on a workers table, laid out like a pool's worker list: one
row per device with its label, status, rate over 5 minutes and over
1 hour, the device's own report, accepted and rejected shares, reject rate, last
share, current share difficulty, protocol and latest issue. Tab switches to the
overview, the arrow keys, PgUp/PgDn, Home and End move the highlighted row
(PR #42; the overview scrolls), Enter opens its Device panel, and `a` opens
Advanced settings: the values the server started with (listeners, start
difficulty, pools, a pool fee, a launcher's host fee) and the donation.
While the server runs your own P2Pool or mines at a P2Pool
node, `p` opens P2Pool's own screens (docs/p2pool.md, "P2Pool's screens"). An
address-only worker still gets its own row and unique work. Both rates come
from validated shares after a 30-second warm-up; they are statistical
estimates, so compare the 1-hour rate with the device's own figure. Up to 64
closed sessions remain visible. JSON `device_details` contains the same rows,
including last-share age and SV1-local reject counts.


A device on the local network keeps one row and one label through
reconnects. When it connects again from the same local address, it takes over
its offline row and the number in its label (`rig1 #12` stays `rig1 #12`).
This also works when the device comes back before Pickaxe sees its old
connection drop, as after a power cut: until then the new connection shows a
new number beside the old row, and when the old connection closes, the new one
takes its number. A short extra connection that a firmware opens
beside its mining one, closed within a minute, leaves no row. A device
connecting from this computer or from a public address gets a new row and label
on each reconnect. The address itself is never shown or written to the JSON
status.

Behind a Tailscale subnet router, a VPN gateway or carrier-grade NAT, many
devices share one address. A device there that goes offline stays as an
offline row while the others mine. But when one of them reconnects, it takes
over every offline row on that address and the number of the one that went
offline last, so another device's offline row can disappear and a number can
move to a different device.

"Device says", Temp and Fan are the device's own report. Every 15 seconds
Pickaxe asks each connected device on the local network (private, link-local,
100.64.0.0/10 and IPv6 local addresses, never a public address), all devices
in parallel, from two sources:

- [asic-rs](https://github.com/256foundation/asic-rs) (256 Foundation,
  Apache-2.0) identifies the make, model and firmware once and reads each
  device's own API: Antminer, Whatsminer, Avalon, Bitaxe, NerdAxe, Braiins OS,
  Vnish, LuxOS, ePIC, Auradine and more. It supplies the model, firmware and
  power draw, and the rate, temperature and fans for makes Pickaxe's own reader
  does not know.
- Pickaxe's own read-only reader (the CGMiner API's `summary` and `estats` on
  port 4028, or Bitaxe's `/api/system/info`, three seconds per device) leads
  where it is closer to the device's own app: the 5-minute rate (asic-rs reads
  Avalon's 1-minute rate), the hottest temperature, the fan as the device
  states it, and Avalon Nano power (asic-rs reads the Nano's input voltage,
  27.56 V, as 2,756 W). It also answers alone for a device asic-rs cannot
  identify, which is asked again after five minutes.

Pool settings (their worker names are often payout addresses), MAC
addresses, serial numbers and host names are never collected. Device
addresses are used only for these queries and never appear in the dashboard
or JSON. The overview page (Tab) shows each device's model and power.

The setup screen starts the same server: choose ASIC, then "BCH +
merge-mined CashTokens", and set a payout address and your BCH node. It listens on
the local network (SV1 on port 3333, SV2 on 3336) and the workers page shows
this computer's address to point devices at, and names each device by the
worker name its owner set (`rig1`, or `rig1` in `ADDRESS.rig1`; an address
alone is never shown); `i` opens Connection info, with
every address (your network and Tailscale), SV1 for stock firmware and SV2
with the authority key in the address (`stratum2+tcp://HOST:3336/KEY`), each
ready to copy. SV1 has no encryption, so use it on a trusted network.

Your BCH node: the setup's BCH node list looks for Bitcoin Cash Node on this
computer (`127.0.0.1:8332` on mainnet, `127.0.0.1:48332` on Chipnet) and offers
it with its version and sync height; Enter saves it. BCHN answers once its
`bitcoin.conf` has `server=1` (and `chipnet=1` for Chipnet). With no
`rpcpassword` set, BCHN writes a login cookie at every start and Pickaxe reads
it from BCHN's default folder (`%APPDATA%\Bitcoin` on Windows, `~/.bitcoin` or
the service's `/var/lib/bitcoind` on Linux, `~/Library/Application
Support/Bitcoin` on macOS, with `chipnet` inside it for Chipnet), so no
password is needed; `PICKAXE_NODE_RPC_COOKIE` names a cookie file elsewhere. A
node on another computer needs its RPC login in the address
(`http://USER:PASSWORD@HOST:PORT`) or in `PICKAXE_NODE_RPC_USER` and
`PICKAXE_NODE_RPC_PASSWORD`. `check-node`, the dashboard and `watch` show the
node's client and version, and a node that cannot be used is named with its
reason, such as a refused login or a node still synchronizing.

Several nodes: add more to the node list (node1, node2, …). The server starts
on the first that gives a synchronized template and moves to the next, in
order, whenever its node gives none; it tries the new node at once, and the
failed one waits at the back of the list. The dashboard and `watch` show
"node 2 of 3" and the status counts the moves. Found blocks are saved whole,
so a block waiting for a reply goes to whichever node is in use. The block
journal belongs to the network and payout, not to one node, so the server
also starts when its first node is down; a journal written by an older
build opens while its node is still configured.


On the workers page, the arrow keys, PgUp/PgDn, Home and End move a
highlighted row. Enter (or `c`) opens the Device panel for it, online or
offline, so a device that stopped mining can be restarted from its offline
row. The highlight stays on its device when rows re-sort (online rows come
first) and when the device reconnects. The table scrolls to keep it in view.

The panel shows the device's model, firmware and power, and how it is reached:
"local network", "Tailscale/CGNAT" or "IPv6 local". It never shows the
device's address, not even inside a device's reply or error. An offline row
shows how long it has been offline and uses the address its device last
connected from.

While the panel opens, Pickaxe identifies the device in the background, for at
most ten seconds. It then lists what that make and firmware support through
asic-rs: Restart, Pause and Resume mining, and blink or stop blinking its
light to find it. Avalons also get one work level down or up, through
Pickaxe's own Canaan `ascset worklevel` commands, within the device's own
range (asic-rs sets power in watts, which Avalon work levels are not). Restart
on any Avalon is Canaan's own reboot (`ascset 0,reboot,0`). asic-rs's Avalon
restart only restarts the mining program, and its Avalon Home Q has none. A
device asic-rs does not identify offers Pickaxe's own Restart (Canaan's
`ascset` reboot or Bitaxe's restart endpoint) and work levels.

The panel also sets the fan and the power where the device allows it:

- **Fan speed:** `a` for automatic (the device follows its temperature), or a
  speed typed in percent. Through asic-rs on stock Antminer, ePIC and Proto
  firmware. On an Avalon through Canaan's `ascset 0,fan-spd` (15% to 100%), and
  on a Bitaxe or NerdAxe through AxeOS's settings.
- **Power:** a limit in watts where asic-rs sets one (Braiins, VNish,
  WhatsMiner, Auradine, Proto, SealMiner, and ePIC through its tuning), or the
  Low, Normal and High modes (stock Antminer). An Avalon gets Canaan's work
  modes when it lists `workmode`, beside its work levels.

An Avalon lists the settings it accepts in its `ascset 0,help` reply, which
the panel reads once when it opens. A setting it does not list is not offered.
When the list cannot be read, the setting is offered and the device decides. A
Bitaxe accepts changes only from its own local network: through Tailscale or a
VPN it answers that it refuses, and the panel says so.

**Pools.** "Pools…" reads the device's pools when you ask, marks the one that
is this server and which one it mines on now, and shows each pool's worker
name, never a payout address. `n` puts a new pool first: type its address with
its port (as in `stratum+tcp://pool.example:3333`), the worker and, if the pool
wants one, a password. `h` puts this server first again, with the worker the
device already used here. The device's other pools stay as backups, as many as
it holds (three on most, two on a Bitaxe). Before anything is sent, the panel
shows the list the device will hold, what is dropped, and what the change
means: while pool 1 works, the device stops mining on this server, so its
shares, any block it finds, merge-mined token wins and the donation from its
work go to that pool. Pools are written through asic-rs on most makes, with
Canaan's `setpool` on Avalons (it needs the Avalon's web login, entered with
`l`, and the device reboots), and through AxeOS on a Bitaxe (it restarts).
Firmwares that do not report pool passwords keep the backups with password
`x`; the confirmation says so.

**Device logins.** Most firmwares answer Pickaxe with their default login.
When a device refuses an action because its owner changed the login, the panel
says so: press `l`, type the device's login (the username comes filled in with
the firmware's default; the password shows as dots), and the action is sent
again with it. `l` works at any time, for example for a stock Antminer whose
password was changed, which cannot even be identified without it. The login is
saved only after the device accepts it, in `<config>.sv2-logins.json` beside
the server's config, readable by this computer's owner alone. It is used only
for that device and only for the firmware it was saved for, since another
device may get the address later. It is never shown, logged or written to the
status file.

Each action and setting needs a confirmation, goes only to a device on the
local network or Tailscale, and shows the device's reply. The panel takes
every key, so `q` there never stops the server. Esc goes back.

An offline row's address may since belong to another device, for example
after its DHCP lease passed on. So for an offline row Pickaxe looks at the
device there afresh, and offers actions only if it identifies as the same make
and model the row reported while online. When that cannot be compared (the
device is not one asic-rs identifies), actions are offered only within ten
minutes of the row going offline. Two devices of the same model cannot be
told apart this way.

The panel refuses to control a worker in these cases, and says why:

- Its address is not known: it connected from this computer or from a public
  address.
- Its address is shared. Behind a Tailscale subnet router, a VPN gateway or
  carrier-grade NAT, every device has the gateway's address, and commands
  would reach the gateway, not the device. An address counts as shared when
  two connections from it are each a minute old, or once two devices there
  each kept mining for a minute after the other connected. That second mark
  stays, even after one of them goes offline, until no row from the address
  remains. A firmware's short extra connection beside its device does not
  count. Control such devices from their own network.
- Several connections from its address are all under a minute old, for
  example right after the server starts. Pickaxe cannot tell yet whether they
  are one device. Open the panel again a minute later.

`stratum-v2 watch` has the same highlight and Device panel. It acts on the
devices itself, never through the server: it takes each worker's address from
`<config>.sv2-devices.json`, which the server keeps beside its config,
readable by the server's user alone, and uses the server's saved device
logins. So run watch as the server's user (for example `sudo -u pickaxe
pickaxe stratum-v2 watch --config …`); otherwise the panel says it cannot read
the list. Every address in that file is checked again before use, so an edited
file cannot point Pickaxe at a public address. Device addresses never go into
the status file, which everyone can read and which service logs print.

A server running without a screen, for example as a service with
`--no-tui --json`, saves the same status once a second beside its config
(`chipnet.sv2-status.json` for `chipnet.json`). On that machine,
`stratum-v2 watch` with the same network flag and `--config` shows the
server's workers table, read-only: it never connects to the server or changes
anything, and `q` leaves the server running. The status file holds no payout
addresses or credentials; reading a service's state directory may need
`sudo`. The header shows "Server not updating" when the saved status is older
than five seconds. Its `ready` field is true when local templates are
published, or in pool mode while at least one device is connected through a
remote pool.

The dashboard also shows the public authority key that devices must pin. Its
private key is created beside the config as `chipnet.sv2-key`, protected with
the same owner-only file mechanism as saved RPC credentials. Invalid existing
keys cause an error instead of silent identity replacement. Press `q` to stop;
`--no-tui` provides JSON status and Ctrl+C shutdown.

Use `--sv1-listen LAN-IP:3333` for SV1 firmware on your trusted mining LAN;
configure the ASIC with `stratum+tcp://LAN-IP:3333` and a worker identity (an
address alone is accepted; a worker suffix is optional). This
local listener uses the server's configured payout, never an address supplied
by the ASIC username. SV1 has no encryption or access authentication; its
authorize method registers a worker identity, and does not validate a password.
The adapter's connection to the local SV2 server is encrypted and pins its key.
It supports version-mask negotiation, subscribe/authorize in either order,
and forwards success only after upstream share validation. Node block acceptance
is reported separately. Jobs, pending replies, input size and setup/partial-I/O
time are bounded. The adapter handles one extended channel per device. Avalon
Nano 3 has been tested; Antminer and native Bitaxe SV2 validation remain
pending. Each listener currently caps connections at 64; this is not a claim
of 1,000-device capacity.

### Pool mode: your devices at a remote SV2 pool

Solo mining on your own node stays the default. To mine at a Stratum V2 pool
instead, such as another Pickaxe server or a BCH SV2 pool, give the pool's
address and authority key:

```text
pickaxe_miner stratum-v2 serve --config mainnet.json --sv1-listen 0.0.0.0:3333 \
  [--listen 0.0.0.0:3344] \
  --upstream POOL-HOST:PORT --upstream-key POOL-AUTHORITY-KEY [--upstream-user IDENTITY] \
  [--upstream BACKUP-HOST:PORT --upstream-key BACKUP-AUTHORITY-KEY ...]
```

Repeat `--upstream` and `--upstream-key`, in the same order, for backup pools.
A pool's one-line SV2 address carries its key, so `--upstream
stratum2+tcp://HOST:PORT/KEY` needs no `--upstream-key`; the setup's Pool row
takes the same line and fills the key. An SV1 pool address
(`stratum+tcp://…`) is refused: Pickaxe joins SV2 pools only and translates
SV1 for the devices on this side.
Each device takes the first pool that completes the handshake, the setup and
the channel, so a pool that is down, or one whose certificate fails, is
skipped; a device that reconnects starts again from the first pool. A device
at a later pool comes back by itself: while any device is at one, Pickaxe
tries a Noise handshake with the first pool, pinned to its key, every 10
seconds, and once the first has answered for 30 seconds without a break the
session at the later pool ends and the firmware reconnects to the first. A
first pool that answers the handshake but refuses the setup or the channel
sends devices back to the later pool, so they move about every 30 seconds
until it is fixed. All pools share the identity. If every pool fails, the device's row shows the last
pool's reason.

No node runs, and with `--upstream` one of `--sv1-listen` and `--listen` is
required (both may be given). SV1 devices point at
`stratum+tcp://LAN-IP:3333` as usual. `--listen` opens the SV2 door:
SV2-native devices such as a Bitaxe point at `stratum2+tcp://LAN-IP:PORT` and
mine at the pool through this server, which speaks SV2 to the device here and
to the pool there. Connection info shows the door's address carrying the
authority key the device pins, the same key a device pins when this server
serves its own work. This mode binds no default port, so a node and its
P2Pool on this computer keep `127.0.0.1:3336`.
Each device gets its own encrypted SV2 connection to the pool, pinned to the
pool's key, and an extended channel opened with `--upstream-user`: an account
or worker name, or for a solo pool your payout address with an optional
`.worker` suffix. Without `--upstream-user` it is the configured payout
address, and a device's typed username is never used at the pool, whether the
device arrives at `--sv1-listen` or at the door; only a coinbase length in an
SV1 device's username can be ([older ASICs](#older-asics-and-long-coinbases)).
The identity is never printed or saved in the status file. The channel
declares the hashrate a start difficulty means
(`--start-difficulty`, in whole hashes a second, rounded up so the pool's own
rounding lands on at least that difficulty), or 1 TH/s without one, and pools set
their first difficulty from that. With a start difficulty the granted target is
clamped to it once, at the channel's open, so a pool that ignores the declared
rate never starts a device easier than asked; later adjustments, including
lowering the difficulty, pass through unchanged.

#### At a BCH P2Pool node, the login decides who owns the shares. A
node with no share address of its own refuses a bare payout login
(`share-address-required`); the adapter then asks once more under
`<payout>[.<worker>],p2p=<share address>`, the share address of that payout.
A node with a share address of its own refuses another one
(`invalid-share-address`); the adapter does not ask again without `,p2p=`,
because at such a node every share belongs to the operator's address, and
the workers page says so. The donation channel names its share address the
same way as the device's. A refusal the
adapter cannot answer shows on the workers page, for example "upstream needs
a P2Pool share address", instead of a generic connection failure. The
setup's Join P2Pool fills in `,p2p=` itself.

Pools may acknowledge shares in batches, so in pool mode a device gets its
reply once the adapter has checked and forwarded the share, and the workers
page counts the pool's own verdicts as they arrive. A pool that changes a
channel's extranonce or asks for a reconnect closes that device's connection,
and the device reconnects for a new channel. A pool must allocate at least
eight miner extranonce bytes per channel; the adapter gives each device four
bytes of its own as extranonce1 and lets it roll four as extranonce2, and puts
the pool's channel prefix into the coinbase part the device receives.

The donation applies in pool mode too, as mining work: since the pool builds
the blocks, Pickaxe cannot add a coinbase output, so the whole BCH donation
setting (1% by default, in Advanced settings or `--donation`) is
that share of each device's accepted work, mined at the same pool under the
donation address on a second channel. Shares are weighted by their submission
target, not counted equally across difficulties; a switch sends the channel's
difficulty and a clean job, so the device never reconnects or falls back to
its own backup pools. A pool that refuses
the second channel, for example one whose usernames are accounts rather than
addresses, keeps the device mining on its own channel, and the workers page
shows why. So does a pool that opens the second channel but refuses its
shares, or never answers them within two minutes: after eight such donation
shares in a row, since only accepted donation shares repay the
donation's work. Native SV2 devices such as Bitaxe can connect to SV2 pools
themselves, or to this server's door (`--listen`), where each of their
channels and the donation's own channel are opened at the pool as the SV1
devices' are.

#### Older ASICs and long coinbases

P2Pool pays its miners in the coinbase, so the coinbase of every job grows
with the pool. A device that cannot read it takes no new job and mines on for
nothing, without an error. The adapter therefore tells a BCH P2Pool node how
long a coinbase each SV1 device reads: `,max-coinbase=<bytes>` in the login of
the device's channel, and of the donation's.

| Its name in `mining.subscribe` | Bytes |
|---|---|
| Antminer S21, Braiins OS | 2250 |
| Whatsminer, Bitaxe | 6500 |
| ePIC, VNish | 16000 |
| NiceHash | 500 |
| any other | 750 |

These are the lengths OCEAN's gateway sends each device; they were not
measured here. An Avalon Nano 3 reads 6144 (measured), but calls itself
`cgminer` as old stock firmware does, so it gets 750. A length that is too
short costs no shares: a block the device finds pays more of the miners
through P2Pool's payout tree. For the whole length put `,max-coinbase=6144`
after its username. Where each miner has their own channel (`--own-p2pool
--public`), it opens at the login, so a device that logs in before it gives its
name gets 500.

To set the length yourself, put `,max-coinbase=<bytes>` (500 or more) after
the device's username, or after `--upstream-user` for every device. The
device's own comes first. Together with `--p2pool-prepare-api` it cannot go
into `--upstream-user`: the server does not start.

The option needs a P2Pool node of January 2027 or newer; an older node ignores it.
Where every device mines under one identity, the adapter opens the device's
channel when it connects and once more when it has said what it is, and closes
the first. A node that refuses the length keeps the device on its first
channel, and the workers page says so. While a node does not answer, the
device mines on its first channel after 3 seconds, and nothing goes to the
donation's channel.

The adapter knows a P2Pool node by the share address (`,p2p=`) in the login
the device's channel opened with. A plain payout address gets one from the
adapter where the node asks for it. A channel that opened without one gets no
length by itself, and a length in a device's username does nothing there: at a
node with a share address of its own, or at another Pickaxe that runs
`--own-p2pool --public`, put `,max-coinbase=` in `--upstream-user`. Without
`--public` the other Pickaxe opens every channel under its own login, and the
length is lost there. A login with options is used as it is: where the node
needs a share address, name `,p2p=` beside the length.

Every pool of the list gets the same login, so a backup that is not P2Pool is
asked for the length too when the login has `,p2p=`. Refused or not answered,
the device stays on its first channel as above. A pool that closes the
connection instead loses the device each time, so it does not belong in the
same list.

Nothing is added for SV2 devices. On a standard channel they never see the
coinbase. One on an extended channel can name a length in its login where each
miner has their own (`--own-p2pool --public`), and with `--upstream` in
`--upstream-user`. With `--own-p2pool` alone there is no place for it.

The local server's own jobs under Job Declaration at P2Pool
(`--p2pool-prepare-api`) follow the same table. One job goes to every device,
so it is kept to the shortest length among the SV1 devices connected at that
time; the other devices lose no shares by it. A length after a device's own
username counts there too. When a device comes that reads less than the current
job, the server asks P2Pool for a shorter one at once, and the device gets its
first job when that is there, or after 3 seconds any job. At a node that
ignores the option the jobs stay long, and the workers page says so. SV2
devices do not count.

#### `--own-p2pool` (with `--sv1-listen`, instead of `--upstream`)
mines at your own BCH P2Pool node: the server installs, updates and starts
P2Pool with the configuration's node, ZMQ block notices and payout, mines at
it as at any SV2 pool under `<payout>,p2p=<share address>`, shows P2Pool's
and the node's lights on its dashboard, and stops P2Pool when it stops. See
[p2pool.md](p2pool.md).

Evidence, 2026-10-08: Pickaxe's own server as the pool, over TCP with Noise
and a host name (two blocks mined, both counted by the adapter), and SoloFury's
BTC SV2 endpoint, read-only with a throwaway identity: setup accepted, extended
channel opened with a 4-byte extranonce prefix and 8-byte extranonce2,
difficulty 1024, and a first job delivered to an SV1 device stand-in.
SoloFury's BCH SV2 endpoints run CashStratum, which signs its certificate with
format version 1; the SV2 spec requires 0 and requires clients to refuse other
versions, so Pickaxe reports "upstream certificate version is not SV2's" there.
CashStratum fixed its source in v1.2.5
([cashstratum/cashstratum#3](https://github.com/cashstratum/cashstratum/issues/3));
the read-only recheck of `eu-bch.solofury.com:7333` on 2026-10-17 still received
the old certificate version. That endpoint must upgrade and restart before
its BCH interoperability can be retested; Pickaxe never relaxes the check.

### Fallback pools and coming back


Solo mining can name pools to fall back on while the node gives no work:

```text
pickaxe_miner stratum-v2 serve --config mainnet.json --sv1-listen 0.0.0.0:3333 \
  --fallback-pool stratum2+tcp://POOL:3336/KEY [--fallback-pool ...]
```

- While the node answers, SV1 devices mine on it as usual. When it stops, the
  server stops giving work, the devices' sessions end after the 3-second
  grace, and the SV1 adapter opens their next sessions at the first fallback
  pool that takes them (each pool's key travels in its address; the identity
  there is the payout address; the donation works as at any pool).
- Once the node has given work for 30 seconds without a break, the sessions
  at a fallback pool end, and the adapter takes the devices back to the node.
  The 30 seconds keep a flapping node from bouncing devices.
- The same rule brings devices back to Job Declaration (`--job-declaration`):
  while the pool refuses the miner's templates they mine the pool's own jobs,
  and they come back once Job Declaration has been active for 30 seconds.
- Native SV2 devices such as a Bitaxe use their own backup pool, which the
  Device panel's Pools page can set.
- #### Pool modes: the same rule serves `--own-p2pool`, with your P2Pool
  node in the node's place (green for serving work); see
  [p2pool.md](p2pool.md#pool-modes).
- In the setup, ASIC solo mining has a **Fallback pools** row under
  Advanced: paste up to 8 pools, each with its key, separated by spaces or
  commas. A saved profile keeps them; the server's Advanced page lists them.

### Group channels (proxies such as SRI's translator)


A proxy carries many miners on one SV2 connection, one extended channel
each. Pickaxe's server groups them:

- The extended channels of one payout identity on a connection form a group
  (one per miner at a public pool, one for the whole connection in solo
  mining), announced in each channel's `OpenExtendedMiningChannel.Success`
  (`group_channel_id`); channels never move between groups.
- On each new template a group of two or more gets one job frame addressed to
  the group, instead of one per channel. A channel's first job, its vardiff
  jobs, its targets and its share answers stay its own.
- A grouped connection carries up to 256 channels, against 32 otherwise, so a
  farm behind a translator fits on one connection.
- `CloseChannel` on a group closes every member; a share or `UpdateChannel`
  naming a group is `invalid-channel-id`.
- No groups form on a connection that asks for standard jobs, for a Job
  Declaration client's custom-only channels, or for a Pickaxe SV1 adapter from
  before group support (its firmware field was empty); those get one frame
  per channel, as before.

### Extensions

The mining server answers Extensions Negotiation (0x0001,
`RequestExtensions`) after setup, and discards the frames of any extension
it does not know, as sv2-spec 3.2.1 says. A frame of 0x4C54, 0x4D4D or 0x5052
that was not granted closes the connection (CHIP-2026-12, Handshake Rules
rule 5), as do a malformed `RequestExtensions`, a base message with the wrong
channel bit and anything before setup.

| Type | Name | What Pickaxe does |
|---|---|---|
| 0x4D4D | Pickaxe merge-mining disclosure | Granted when asked: `JobLeaves` after each job that commits a root, `WinProof` after a winning share ([merge-mining.md](merge-mining.md)). |
| 0x0002 | Worker-Specific Hashrate Tracking | Granted when asked. The first `user_identity` TLV field (0x0002, field 0x01, at most 32 bytes of UTF-8) after a `SubmitSharesExtended` names that share's worker: its shares count on a row of their own in the workers table, labelled by the name and never by an address (a name that is one counts on the connection's row). Other fields are ignored, a share without one is taken, and one over 32 bytes is refused with `user-identity-too-long`. Without the grant whole fields are ignored. Bytes that are not whole TLV fields close the connection either way, and a `SubmitSharesStandard` must be exactly its 24 bytes. |
| 0x5052 | Requested Payout Outputs | Job Declaration only ([job-declaration.md](job-declaration.md#extensions)); never granted on a mining connection. |
| 0x4C54 | BCH large templates (Mining) | Granted when asked, and required of a connection that selects its own work. A coinbase suffix over 65,535 bytes follows in `NewExtendedMiningJob.CoinbaseSuffix` chunks (0x07) before its job, and a custom job's outputs over 65,535 bytes in `SetCustomMiningJob.CoinbaseOutputs` chunks (0x06). |
| 0x4C54 | BCH large templates (Job Declaration) | See [job-declaration.md](job-declaration.md#extensions). |
| 0x4C54 | BCH large templates (Template Distribution) | Template Distribution only: granted by the template server and asked for by the template client ([below](#bch-large-templates-on-template-distribution-0x4c54)). |

The answer lists the granted extensions in the order asked; a request for
none of 0x4D4D, 0x0002 and 0x4C54 gets `RequestExtensions.Error` naming what was
asked and requiring nothing, as the Knuth node answers. Unlike Knuth, which
answers only a `RequestExtensions` sent right after setup, Pickaxe answers
one at any time after setup. 0x5052 and 0x4C54 are **experimental
identifiers shared with Knuth**, not in the SV2 extension registry; both
implementations use the same identifiers and byte layouts
(`src/stratum_v2/extensions.rs`, Knuth's `docs/sv2.md`), 0x5052's with the
coinbase tag fields BCH P2Pool defines
([job-declaration.md](job-declaration.md#extensions)). Every integer is
little-endian, a TLV field's type and length included, which the
extension's own examples print big-endian.

A share's time runs from its job's start time through the limit its block
would have: 7,200 seconds past the server's clock, or 720 once Faster Blocks
is active on the parent. Outside that it is `invalid-ntime`.

The SV1 adapter asks every pool for 0x4C54, so a job whose coinbase suffix
comes in chunks reaches SV1 firmware whole, in `coinb2`. A remote pool that
closes the connection on the request gets one new connection without it. A
coinbase over the 1,000,000-byte transaction limit, or a frame of an extension
the pool did not grant, ends the session.

#### BCH large templates on Template Distribution (0x4C54)

The same identifier lifts the limits of `RequestTransactionData.Success`
(one frame, at most 65,535 transactions) on Template Distribution, as the
Knuth node does (k-nuth/kth PR #879, its `docs/sv2.md`, "Template flow"):
only the block size limit bounds a template, and each transaction goes to a
client once. The messages share 0x4C54 with Job Declaration's 0x01 and 0x02
and have the channel bit clear:

| Message | Type | Fields |
|---|---|---|
| `RequestTransactionData.Transactions` | 0x03 | U64 template id, `SEQ0_64K[B0_16M]` transactions |
| `RequestTransactionData.Kept` | 0x04 | U64 template id, U64 base template id, `B0_16M` bitmap |

Each fills at most one frame (16,777,215 payload bytes).

The template server (`--tp-listen`):

- Answers `RequestExtensions` sent after `SetupConnection.Success` and
  before `CoinbaseOutputConstraints`. One that lists 0x4C54 gets
  `RequestExtensions.Success` listing only 0x4C54; one without it gets
  `RequestExtensions.Error`, every requested extension unsupported and none
  required, and the session stays standard SV2. The latest request decides.
  A malformed request, or one after the constraints, closes the session.
- With the extension on, each template's transactions follow its
  `NewTemplate` (and `SetNewPrevHash`) unasked. The first push, and the one
  after an abandoned push, is full: `Transactions` pages of at most 65,535
  transactions in 1 MiB (counted as the core Success counts them), then the
  core `RequestTransactionData.Success` with the rest and empty
  `excess_data`. The list is every page in order, then the Success's.
- A later push is a delta against the base, the last template whose push
  finished, on any parent. It starts with `Kept`: bit i, least significant
  first, is set when the base's i-th transaction (block order, without the
  coinbase) is also in the new template; the bitmap is exactly
  ceil(base count / 8) bytes and its unused high bits are clear. Pages and
  the Success then carry only the transactions the base lacks. A base whose
  bitmap would not fit one frame (over 134 million transactions) gets a full
  push instead.
- Pages are built one at a time as the socket takes them, never a whole
  template at once, and only when no client frame or new template waits. A
  new template abandons a push not yet finished: nothing more is sent for
  it, and the next push is full. So does a template the client can no
  longer name (16 retained, 10 seconds after its parent is replaced).
- `RequestTransactionData` is answered after any push under way, with the
  whole list in pages and the Success, or `stale-template-id` or
  `template-id-not-found`, never `template-too-large`; it leaves the base
  alone. Nothing more is read or offered until the answer is sent, so a
  second request before then closes the session.
- The extension's messages come only from the server once it is on: a
  client's close the session. Before the grant they are discarded like any
  unknown extension's.

The template client (`--template-provider`):

- Sends `RequestExtensions` (request 1, 0x4C54) right after the setup, and
  its constraints without waiting. `RequestExtensions.Success` listing
  0x4C54 turns the extension on; `RequestExtensions.Error` leaves it off,
  unless it requires an extension this client does not implement, which
  ends the link. A provider that goes on to its templates without answering
  leaves it off; one that closes the link on the request gets a second link
  at once, without it.
- With the extension on it never asks for transaction data. It rebuilds
  each template's list: a full push's pages in order and the Success's
  list; a delta's kept base transactions and added ones sorted by
  transaction id (CTOR). The list must be in strict CTOR order and give the
  template's merkle path, or the provider broke the protocol: the link
  closes and the server moves to its next source. A refresh waits 2 seconds
  for a template's push, 2 more after each frame of it, at most a minute,
  and there is no 65,535-transaction limit.
- Without the extension the client works as before: it asks for each
  template's transactions in one `RequestTransactionData.Success`.

Unlike Knuth, a half-closed client is not sent the rest of a push (Pickaxe's
transport ends the session on end of input), and the templates a push may
still finish on are those the client can name, not those of the current and
the replaced tip.

### Templates from a provider (Template Distribution client)


A server can take its templates from SV2 Template Providers before (or
instead of) its nodes:

```text
pickaxe_miner stratum-v2 serve --chipnet --config chipnet.json \
  --template-provider sv2tp://192.168.0.160:48442/KEY [--template-provider ...]
```

The key is the provider's authority key; it may be left out only for a
provider on this computer. Providers are tried in order, then the configured
nodes, and the first that gives a verified template goes first; the server
fails over across all of them as it does across nodes, with job ids that
never repeat. The overview names the active one ("templates from template
provider 1 of 2"), and the status file's `template_source` gives its kind
(`tdp` or `rpc`), place and count, never its address.

- The client declares the coinbase bytes it may add
  (`CoinbaseOutputConstraints`): 122 for the payouts, plus 53 for the
  merge-mining commitment while tokens are mined (175 with the Chipnet test
  token). The template's size limit is the
  provider's transactions, the header and that reserve.
- A template is checked as a node's is: the prefix a minimal BIP34 height
  push of at most 8 bytes, no required coinbase outputs and no excess data
  (either means a Bitcoin provider), the value within the money supply, the
  provider's target no easier than its bits, the transactions full,
  witness-free and in CTOR order, and their merkle path the one announced.
- Template ids must rise, a SetNewPrevHash must name a template announced as
  future (at most 8 wait), and a current template needs an earlier
  SetNewPrevHash; a provider that breaks this, or sends no transaction data
  within 2 seconds, is left for the next source. The client asks for BCH
  large templates ([Extensions](#bch-large-templates-on-template-distribution-0x4c54));
  a provider's frames of any other extension are ignored, as SV2 asks of
  unknown extensions; a Template Distribution message with the channel bit
  set breaks the protocol.
- A provider's new parent is confirmed on the selected network before its
  template is mined: by the first configured node, or by the network's
  Fulcrum servers without one.
- A block on a provider's template is saved in the block journal, sent back as
  SubmitSolution, and counted accepted once the provider names it as a later
  parent; meanwhile the first configured node gets the whole block too.

### Serving templates to a pool (Template Distribution)


A server with its own node can also hand that node's block templates to SV2
pools, Job Declaration clients and P2Pool over SV2 Template Distribution, so
they mine on this node's templates without its RPC login. It is off by
default:

```text
pickaxe_miner stratum-v2 serve --chipnet --config chipnet.json --tp-listen 0.0.0.0:48442
```

In the setup it is the **Serve templates** row under Advanced, for solo mining
and an ASIC pool, on the network's template port: 8442 on mainnet, 48442 on
Chipnet. Joining a pool cannot serve templates: that pool's come from its own
node. The listener uses the mining listener's key, so a client pins the same
authority. Connection info (`i`) lists its addresses, numbered for copying,
and SRI's configuration lines:

```toml
[template_provider_type.Sv2Tp]
address = "192.168.0.160:48442"
public_key = "<the server's authority key>"
```

What a client gets:

- `SetupConnection` for protocol 2, version 2 and no flags. Anything else is
  refused with its error code, echoing unsupported flags, and the session
  closes.
- BCH large templates (0x4C54) when the client asks for it before its
  constraints ([Extensions](#bch-large-templates-on-template-distribution-0x4c54)).
  `RequestExtensions` (extension 0x0001) without it is answered with
  `RequestExtensions.Error`, every requested extension unsupported and none
  required, so the client goes on without them. Any other extension's frame
  is ignored, as SV2 asks of unknown extensions. A malformed or late
  `RequestExtensions`, or a Template Distribution message with the channel
  bit set, closes the session.
- After its `CoinbaseOutputConstraints` (within 10 seconds): on a new parent,
  a future `NewTemplate` and at once its `SetNewPrevHash` (the node's current
  time, `nBits`, and the target `compact(nBits)`); on the same parent, a
  current `NewTemplate` only, unless its bits changed (Chipnet's limit 20
  minutes after the parent), which come as on a new parent; the earlier
  templates are then stale. A lease renewal or a merge-mined token's change
  sends nothing. A change of constraints sends the template again, at most
  once a second.
- The coinbase prefix is the BIP34 height push alone. A BCH template asks for
  no coinbase outputs and has no witness commitment, so the client's outputs
  take the whole `coinbase_tx_value_remaining`.
- Template ids are `max(last + 1, Unix milliseconds)`, rising across restarts.
- A template is withheld, and counted, when 153 bytes plus the client's
  reserve do not fit beside its transactions within the block size limit.
- `RequestTransactionData` returns the transactions in block (CTOR) order. A
  template whose parent was replaced answers `stale-template-id`, an unknown
  one `template-id-not-found`, and, without BCH large templates, one beyond
  SV2's single frame (16,777,215 bytes or 65,535 transactions, possible
  under ABLA) `template-too-large`.
- A client can name its 16 latest templates; those on a replaced parent
  answer for 10 seconds more. At most 8 clients connect at once. A client
  frame over 64 KiB, or more than four transaction-data requests a second,
  closes the session.

A solution (`SubmitSolution`) is assembled into the template's block. SRI's
pools submit a coinbase with BIP141's marker, flag and one 32-byte witness
item; Pickaxe strips exactly those and refuses any other witness, since BCH has
no witnesses and the block carries the plain coinbase. The coinbase script
must begin with the height push sent, the version may differ only in the
version-rolling bits, and the header must meet the target (on Chipnet, and
not be more than 20 minutes after the parent on normal bits, nor at or before
then on the limit's bits unless ASERT gives them). A block that passes
is saved in `<config>.sv2-relay-blocks.json`, owner-only beside the block
journal and never mixed with it, and then submitted and retried like this
server's own blocks until the node answers. A restart, even without
`--tp-listen`, still submits what that file holds. One block per parent is
kept. A solution that fails Pickaxe's checks still goes to the node, at most
one every 10 seconds, and is never saved: a bug in those checks must not drop
a pool's only submission. The overview shows the template clients, the
templates sent and withheld, and the relayed blocks; the status file's
`template_server` has the same counts and never an address.

Sigops are not counted on BCH, which counts SigChecks while scripts run, so
the client's sigops reserve is ignored. Pickaxe's own Template Distribution
client, for templates from another Pickaxe or a native template provider, is
the next step.

The full-template provider checks network, synchronization, tip identity,
CTOR, transaction bytes/IDs, header target and adaptive block size. It revokes
work on an unavailable source. A block is counted accepted only when the
source node returns success or its matching header has positive confirmations;
a share acknowledgement does not establish that.


A temporary template loss revokes jobs immediately but keeps the device
connection for up to three seconds. Recovery cleanly replaces work on the same
channel; a longer outage closes it. Submissions during that gap are rejected,
and expired job leases are never extended. The TUI and JSON report template
failure counts and a sanitized last-error category, separately from actual
device connection errors. A brief outage can still waste firmware work; it
does not count as accepted work merely because the connection stays open.


Solved full blocks are saved beside the config in `chipnet.sv2-blocks.json`
before the device receives its share acknowledgement. The journal is private,
locked against concurrent writers and bound to the node endpoint, network and
configured payout. Changing RPC credentials does not change that binding.
Keep this file when upgrading or restarting: pending blocks are retried from
their original bytes, including after the chain tip changes. Do not delete it
to resolve a startup error or change its source while work is pending.

A missing node reply is pending, not rejected or accepted. Retries back off
from one to 30 seconds; an exact BCHN `duplicate` response means the original
block is already accepted. Explicit permanent validation failures are counted
separately. Pending removal and its completion receipt are one atomic update,
so recovery does not count the same outcome twice. Accepted/rejected block
counters persist; share and retry counters describe the current server run.
The legacy JSON `blocks_unconfirmed` field aliases the current pending count.

The journal holds up to 64 pending blocks and 1,024 recent completion
receipts. A saved block may be as large as the largest block size limit the
node's templates have named, rounded up to a 64 MiB step, at least 64 MiB
and at most 4 GiB (a P2P message's 32-bit length); the pending blocks
together hold at most one such block. BCH's limit follows ABLA, so the bound
follows it too, and a bound above 64 MiB is saved in the journal with the
first block that needs it. These are storage bounds, not BCH consensus
limits. Storage failure or exhaustion stops the server before an
unsaved block is acknowledged. Corrupt or mismatched state is preserved and
causes a startup error. Abrupt-exit, restart, lost-reply and failed-write tests
use synthetic solved blocks; actual node/ASIC evidence is recorded separately.

Each device starts at share difficulty 4096. Vardiff (SRI's reference rules)
then moves it toward about 20 shares a minute, for 1 TH/s miners and 1 PH/s
ones alike, with a floor equal to 1 MH/s. Like ckpool and P2Poolv2, it acts
only on enough evidence (72 shares, four minutes, or a silent minute) and
ignores changes under 25%, which are share luck, so the difficulty does not
jump on a short run of lucky shares. A new target is sent as SetTarget and
at once as a fresh job on the same template, so SV1 firmware receives
`set_difficulty` and a notify that keeps work in flight. When the network has
easier work, the device's target follows it down so firmware does not discard
valid Chipnet blocks, and returns on the next normal template (Chipnet allows
difficulty-1 blocks after a 20-minute gap). On Chipnet a template carries its
parent's time, and a share more than 20 minutes after it on normal bits is
credited as a share but not sent as a block, because the node would refuse
it (bad-diffbits). From that point the server asks the node for a template
at once, and again each second for up to 15 seconds while the template keeps
normal bits, so devices get the job on the limit's bits within about a
second instead of at the next 15-second refresh. A device target limit that cannot
accommodate easier block work is rejected. Older jobs accept shares at the
easier of their own target and the current one, and each share is credited at
the target it met. While merge-mined tokens are mined (none is registered
yet), a device's target is made easier, up to the easiest token target that
needs no block. It is never more than 15 times easier than vardiff's (about 5
shares a second), and never easier than the device allows. Within that range
firmware sends every hash that wins a token. A token target easier than that
is mined best effort. Under Job Declaration a device's target is made easier
up to the pool's share target too, by at most 96 times (see
[job-declaration.md](job-declaration.md#mining-at-a-pool-with-your-nodes-templates)).
Vardiff counts and estimates only at its own target.
Only the first solved block on each parent is saved; later
solutions on the same parent count as shares. SV1 adapter rejects count in the
shared dashboard totals; separate adapter/native connection error fields can
both describe the same disconnected session. Template Distribution, distributed
rigs and pool routing are implemented; the evidence matrix lists the remaining
hardware and independent-provider checks.
BCH uses an adjustable donation, defaulting to 1%: one third of it is mining
work and two thirds is the block reward (shown as 0.34% and 0.67% at the
default). The dashboard shows the total and both parts, each rounded up to
two decimals; fractional satoshis stay with the miner.
In the setup, ASIC mining and Join a pool keep their server options under
**Advanced** on the settings page (Enter on its header opens it): the
donation, the start difficulty, the SV1 and SV2 ports, for solo mining the
fallback pools (see [Fallback pools and coming back](#fallback-pools-and-coming-back)),
and for Join a pool the **SV2 door** (`< >` open and close it, Enter edits its
port: open, SV2 devices connect here and are taken to the pool; closed, only
the SV1 devices at the SV1 port do), the backup pools (each
`stratum2+tcp://HOST:PORT/KEY`,
used in order when the pool fails), the username at the pool (your payout
address by default) and **Your templates** (Job Declaration: off, full
template or coinbase only; see [job-declaration.md](job-declaration.md)). A
saved profile keeps them, door and all. ASIC mining can also mine an ASIC-exclusive token
instead of BCH, once one is registered (see [asic-tokens.md](asic-tokens.md#in-the-setup)).

`--donation 2` selects 2%; the dashboard's Advanced settings (`a`, then `d`
to open the donation) change the saved setting in 0.5% steps. A change is
saved at once and applies after a restart; the running server keeps its
donation until then. 1% is the
minimum in every build; a lower flag or saved rate runs at 1%. Merge-mined tokens share this
setting: two thirds as a split in each token claim, and one third through the
same donation work. GPU token policies remain separate.
Mainnet and Chipnet each donate to their own built-in address
(`src/donation/bch.rs`), checked by the same payout validation as the miner's.
A launcher's host fee (`--host-fee` and `--host-address`, or
`PICKAXE_HOST_FEE` and `PICKAXE_HOST_ADDRESS`; see
[fee-policy.md](fee-policy.md)) applies to BCH solo from your own node's
templates only: each block gets one more coinbase output, the pool fee's, with
the host's percent of what the donation leaves. The donation's outputs are
the same as without it. With a pool, your own P2Pool, Job Declaration or an
ASIC-exclusive token, Advanced settings list it as `not used in this mode`.
The BCH policy is attached to each job; changing the setting never changes an
in-flight job's coinbase. Saved solved blocks retain that policy across restart,
and pre-donation journal entries replay their original bytes.

#### Work-weighted BCH allocation

After the first accepted share, the work adapter accumulates the requested
quota in expected hashes (`2^256 / (target + 1)`) and subtracts work credited
to each donation or pool-fee job. It issues donation work while that quota is
owed, then returns to personal work. A late share keeps its original job's
payout policy and the target under which it was accepted; rejected, duplicate
and unacknowledged shares do not repay a quota. Remote-pool replies use the target and donation rate saved when
the share was submitted, including batched acknowledgements. Batches retain
submission order across the 32-bit sequence-number wrap; a replay, an unknown
sequence, or a zero-count acknowledgement credits no new work. When pending
verdicts reach their limit, the oldest submission is discarded even across wrap,
and missing or expired verdicts are never counted as accepted work.

Before the first accepted share, the existing randomly phased eligible-time
schedule supplies a startup choice. That phase then stays a fraction of the
latest accepted share, not of the first: when vardiff eases a high start
difficulty, the donation and fee jobs come as often as the settled share
size implies. Once shares arrive, idle time, template
refreshes and hashrate changes cannot themselves accrue donation work. A
connection starts a new balance; short sessions and in-flight shares affect
convergence. Firmware does not expose every hash, so this targets a third
of the setting of validated, difficulty-weighted work (shown as 0.34% at the
default 1%), not an exact
hardware hash count or guaranteed fraction of rewards. ASIC-exclusive tokens
retain their own time-based policy. Fractional satoshis stay with the miner;
coinbase amounts and the node's subsidy-plus-fees budget are unchanged.

The server also tallies validated work by the payout of the job it was mined
on (personal, donation or a public pool's fee), apart from the scheduler's
balance. The status file (`<config>.sv2-status.json`) carries this server's
own jobs as `work` (solo or a public pool, compared with the donation's work
share, a third of the setting, shown as 0.34% at the default 1%), and shares
remote pools acknowledged as
`pool_work` (pool mode and fallback pools, compared with the whole setting),
each with `donation_fraction` and `fee_fraction`. `work` is null for an
ASIC-exclusive token and as a Job Declaration client, whose donations are
not this work share.
Over a session it should approach its target; the remaining difference is
about one share's work, so it shrinks as shares accumulate.

The authority encoding follows the [SV2 security specification, section
4.7](https://github.com/stratum-mining/sv2-spec/blob/main/04-Protocol-Security.md#47-url-scheme-and-pool-authority-key).

# Running a server for other miners

In the setup, **Run a pool**, then **ASIC**, offers three modes (the
**Mode** row; a line under it says what differs):

| Mode | A block pays |
|---|---|
| **Public Solo Endpoint** | the miner who found it: others mine Solo through your server |
| **Non-custodial Pool** | everyone on your server, by their work: P2Pool on your server alone |
| **P2Pool v2** | the same, linked with other P2Pool servers |

Either way miners connect with their own payout address as the username,
and each block's coinbase pays directly: there is no pool wallet, no custody
and no payouts to send. You earn a fee that you choose, after the Pickaxe
donation. **Run a pool**, then **GPU rigs**, is a Public Solo Endpoint for
GPU rigs; see [below](#a-public-solo-endpoint-for-gpu-rigs).

## Start a Public Solo Endpoint

The server builds blocks from your own BCH node, as solo mining does (see
[stratum-v2.md](stratum-v2.md)). In the setup choose **Run a pool**, then
**ASIC**, keep the mode **Public Solo Endpoint**, and set the fee on the
settings page. The rest is under **Advanced** on the same page (Enter opens
it): where the fee comes from and its address, the pool's name, the start
difficulty, the SV1 and SV2 ports, serving templates, whether miners may use
their own templates, and the donation. A saved profile keeps them all and
reopens in its mode. From a terminal:

```text
pickaxe_miner stratum-v2 serve --config pool.json \
  --listen 0.0.0.0:3336 --sv1-listen 0.0.0.0:3333 \
  --public --pool-fee 2 --pool-fee-mode coinbase --pool-fee-address <q or p address> \
  --pool-tag "/MyPool/"
```

`--start-difficulty N` sets the share difficulty devices start at (4096 by
default); a farm of fast ASICs starts nearer its own, and vardiff moves each
device toward 20 shares a minute from there.

`--pool-tag` (the setup's Pool name row) writes your pool's name into the
coinbase of every block the pool finds, as pools such as ViaBTC do, so block
explorers show it. It is never refused: the spaces at its ends are dropped,
a longer name is cut to 20 characters, and one with a character other than
printable ASCII is left out, each with a warning. Without it no name is
written.

Add `--chipnet` to test on Chipnet first. Open ports 3333 (SV1) and 3336 (SV2)
to the internet, through your router's port forwarding or on a server. SV1
is not encrypted; SV2 is, and miners pin the authority key the server prints
when it starts.

## A Non-custodial Pool, or P2Pool v2

#### Pool modes

The server above is a **Public Solo Endpoint**: each miner keeps the blocks
they find. In a **Non-custodial Pool**, people on your server share every
block by their work: P2Pool runs inside, on its own share chain, alone.
**P2Pool v2** is the same, linked with other P2Pool servers. There is no
pool wallet either way: each block's coinbase pays everyone directly.

In the setup, choose either as the **Mode**. The fee is paid in the coinbase,
at most 10% (no fee source row); the pool name is the pool signature of P2Pool,
which P2Pool cuts to fit its tag. **Advanced** adds the **Pickaxe donation** (the rate of
your server, mined as work), the **P2Pool donation** (its own, 0% to 10%, 1% by
default) and fallback pools; P2Pool v2 adds **Peers** on the main rows (yours,
kept in P2Pool's settings as `pickaxe p2pool set --peer` keeps them; "no
seeds yet" while Pickaxe carries none). With **Block notices** off (Knuth and
other nodes without ZMQ), a **Node P2P** row shows the address P2Pool hears
of new blocks on, by default your node's host with 8333 (48333 on Chipnet);
Start asks for it when that cannot be told. P2Pool itself still needs Bitcoin
Cash Node: when the node list found another node, the settings say so. A
profile keeps the mode and every row, and Start runs:

```text
pickaxe_miner stratum-v2 serve --config pool.json \
  --listen 0.0.0.0:3336 --sv1-listen 0.0.0.0:3333 \
  --own-p2pool --public [--p2pool-standalone] \
  --pool-fee 1 --pool-fee-address <q or p address> --pool-tag MyPool \
  [--p2pool-donation 1] [--fallback-pool stratum2+tcp://HOST:PORT/KEY]
```

Miners connect as below, with a `q` (P2PKH) address as their username, as
P2Pool pays shares to a key; each mines under their own address, never
yours. Four cuts, each separate:

| Cut | Goes to | Set by | Paid as |
|---|---|---|---|
| Pickaxe donation | the Pickaxe project, paid by whoever runs Pickaxe (you) | your donation setting, or a miner's higher `,donation=` (never lower); a joining Pickaxe's own donation channel is credited, as under "Fees" | mining work, on a second channel at P2Pool (closed with the device's), for SV1 devices and SV2 devices on extended or standard channels |
| P2Pool donation | the P2Pool project | you, as P2Pool's runner: `--p2pool-donation`, 0% to 10% (1% default) | each block's coinbase |
| Operator fee | you, the host | `--pool-fee` (at most 10%, from what P2Pool's donation leaves) and `--pool-fee-address` | each block's coinbase only |
| The rest | the miners | | each block's coinbase, by their work |

`--pool-tag` is the pool signature of P2Pool here, the operator line of its
coinbase tag. It is never refused: P2Pool drops spaces and slashes at its
ends (so `/MyPool/` is `MyPool`), cuts it to what the node line of the tag
leaves (at least 24 characters, 36 beside `BCHN 29.2.1`) and writes `Unknown`
for none, or for a name with other than letters, digits, spaces, `.`, `_` and
`-`.
Details, fallback pools and nodes without ZMQ are in
[p2pool.md](p2pool.md#pool-modes).

## Running the pool as a service

The ASIC server has run this way on Debian since 2026-10-08 (solo, on
Chipnet, with an Avalon Nano 3). Linux (systemd), as
`/etc/systemd/system/pickaxe-pool.service`, with its own user and state
directory:

```ini
[Unit]
Description=Pickaxe pool
After=network-online.target
Wants=network-online.target

[Service]
User=pickaxe
WorkingDirectory=/var/lib/pickaxe
ExecStart=/opt/pickaxe/pickaxe stratum-v2 serve --config /var/lib/pickaxe/mainnet.json --listen 0.0.0.0:3336 --sv1-listen 0.0.0.0:3333 --public --pool-fee 2 --pool-tag /MyPool/ --no-tui --json
Restart=always
RestartSec=10

[Install]
WantedBy=multi-user.target
```

Then `sudo systemctl enable --now pickaxe-pool`; `journalctl -u pickaxe-pool -f`
shows its JSON lines, the first of which lists the addresses miners use under
`connect`, and `sudo -u pickaxe /opt/pickaxe/pickaxe stratum-v2 watch --config
/var/lib/pickaxe/mainnet.json` shows the workers table, where Enter opens a
device's Device panel (run it as the service's user, which alone can read the
device addresses the server keeps). On
Windows, a task that starts the pool at logon:

```text
schtasks /Create /TN "Pickaxe pool" /SC ONLOGON /TR "\"C:\Pickaxe\pickaxe.exe\" stratum-v2 serve --listen 0.0.0.0:3336 --sv1-listen 0.0.0.0:3333 --public --pool-fee 2 --no-tui --json"
```

A GPU pool runs the same way with its `mine --rigs-listen 0.0.0.0:3340
--rigs-only --rigs-public ... --no-tui` command ([farm.md](farm.md#running-rigs-as-a-service)).

## How miners connect

Press `i` on the dashboard for **Connection info**: every address miners use,
for your network and (with Tailscale running) your Tailscale address, with a
number key to copy each line, and what to put as username and password. The
JSON start line (`--no-tui`) lists the same addresses under `connect`.

- SV1 ASICs (most home miners, and every stock Antminer, Avalon and
  Whatsminer firmware, the Antminer S19 and the Avalon Nano 3 included): pool
  `stratum+tcp://<your host>:3333`, username their payout address
  (`bitcoincash:q…` or `p…`, the prefix may be left out), optionally followed
  by `.worker`, any password. Pickaxe translates SV1 for them, so only the hop
  between the device and the pool is SV1.
- SV2 firmware, such as Braiins OS (which runs on Antminers) and Bitaxe:
  `stratum2+tcp://<your host>:3336/<authority key>`, the one-line form ckpool
  and Braiins publish, with their payout address as the user identity.
  Another Pickaxe joins with that same line (Join a pool).
- A username that is not a payout address on the pool's network is refused
  when the device authorizes, with that reason.
- A miner may raise their own Pickaxe donation by adding
  `,donation=<percent>` to the username (0 to 100 in 0.5% steps, such as
  `bitcoincash:q….rig1,donation=3`): the higher of that and your setting
  applies, once. It never lowers your setting and never changes your fee.
  Details are in [merge-mining.md](merge-mining.md#the-login-option).
- The workers page names each device by its worker name (`rig1` in
  `bitcoincash:q….rig1`), never by its address; a device that gives only an
  address keeps a generated label.

## Miners in other places

- On your network, the addresses on Connection info work as shown.
- **Tailscale** is the easy way to reach a pool from elsewhere without opening
  router ports: computers signed in to the same Tailscale account see each
  other at their Tailscale addresses, which Connection info shows.
  [Headscale](https://github.com/juanfont/headscale) runs the same network on
  your own server.
- ASICs cannot run Tailscale themselves. At their site, run Pickaxe on any
  computer with **Join a pool**, pasting this pool's SV2 line, and point the
  ASICs at that computer: their SV1 stays on that site's network and only
  encrypted SV2 crosses the internet.
- A server for anyone forwards its ports and publishes
  `stratum+tcp://<your domain or public IP>:3333`. Pickaxe never opens router
  ports by itself.

## Fees

- **Order**: the Pickaxe donation comes off first, in full: your rate (1%
  by default; Advanced settings or `--donation`) or the miner's
  own `,donation=` when it is higher, never both added. Your pool fee comes
  off what is left, and the miner keeps the rest.
- **Paid once**: a miner whose own Pickaxe joins your Public Solo Endpoint
  with Join a pool (its SV1 adapter) already donates on a donation channel
  of its own, on the same connection, whose work pays the donation whole,
  with no fee. The server credits the share of that miner's accepted work
  it sees on that channel over the last hour, up to the miner's rate, and
  takes only the rest. Text alone, such as
  `,pickaxe-donation=0`, credits nothing. The workers page and the Device
  panel show each miner's rate and that credit (`own`).

  For example, at your 2% a miner whose Pickaxe visibly mines 1.5% for the
  donation gives 0.5% more of their work through your server; at your 1.5% a
  miner who types `,donation=3` gives 3%, not 4.5%.
- **Merge-mined tokens**: each miner mines a root of their own, so their
  token wins pay them, with the donation and your fee taken from each win as
  from a block (your coinbase fee in full, two thirds in `both` mode; fee
  work pays you whole). Miners that ask can see their leaves; standard
  channels' leaves go to `<config>.sv2-leaves.jsonl`, which you may publish
  (see [merge-mining.md](merge-mining.md#disclosure)).
- **Where the fee comes from** (`--pool-fee-mode`):
  - `coinbase`: an output to your fee address in every block a miner finds;
  - `work`: that share of each miner's difficulty-weighted accepted work mines to your fee address,
    so a block found then pays you in full, with no money passing through
    anyone;
  - `both`: one third work and two thirds coinbase, the donation's own split.
- **Fee address** (`--pool-fee-address`): a `q` (P2PKH) or `p` (P2SH, such as
  a multisig, with a 20-byte or 32-byte hash) address; by default your payout
  address.

For example, with the default 1% donation and a 2% coinbase fee, a block
paying 3.125 BCH pays the donation 0.02083333 BCH (its coinbase part; its work
part is separate mining work), your fee address 0.06208333 BCH, and the miner
3.04208334 BCH.

The dashboard header, in the terminal and the window, names the mode and its
fee: `Public Solo Endpoint, fee 2.00% from coinbase` (or `Non-custodial
Pool, fee …`, `P2Pool v2, fee …`). With SV2,
miners see every coinbase output in the jobs they receive, so nobody can hide
a fee; with SV1 they can decode the coinbase parts of each job.

## Miners' own templates


`--accept-job-declaration` lets miners mine their own node's templates at
your pool (SV2 Job Declaration), on the pool's SV2 port, in both of the
spec's modes (or one, with `full` or `coinbase`). Their coinbase must pay your
fee and the Pickaxe donation (the higher of your setting and the miner's
`,donation=`) in full, whatever your fee mode, because their jobs cannot rotate
work; the pool checks every custom job's outputs before
accepting it. With Full-Template, a miner declares the transactions too: your
node checks the template (`validateblocktemplate`) and gets the miner's blocks
as well as the miner's own node. With Coinbase-only, only their nodes submit
their blocks. In the setup it is the **Miner templates** row under Advanced
(off by default). Details, the error codes and the token format are in
[job-declaration.md](job-declaration.md).

## Templates for other pools and P2Pool


Your node's templates can also serve other pools: the **Serve templates** row
under Advanced (or `--tp-listen 0.0.0.0:8442`, 48442 on Chipnet) lets an SV2
pool, a Job Declaration client or P2Pool take them over SV2 Template
Distribution, pinned to your server's key. Their blocks pay their own
coinbase; Pickaxe saves each one before sending it to your node and retries
until the node answers. Details and SRI's configuration lines are in
[stratum-v2.md](stratum-v2.md#serving-templates-to-a-pool-template-distribution).

## A Public Solo Endpoint for GPU rigs

In the setup choose **Run a pool**, then **GPU rigs**: this computer
coordinates other people's rigs on port 3340, with no GPU of its own. Each rig
mines for its own address and its wins are claimed to it, as on a Public Solo
Endpoint. A token claim pays
one address, so your fee is a share of each rig's mining time, after the
donation, paid to a `q` address. Connection info (`I`) shows the command a rig
runs to join, with its own address in place of `YOUR_BCH_ADDRESS`. From a
terminal, and the details, see [farm.md](farm.md#a-public-gpu-pool).

## Not yet

- Tested end to end with simulated SV1 and SV2 devices on a test node, not
  yet with real public miners.

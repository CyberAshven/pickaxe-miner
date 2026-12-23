# What Pickaxe needs from a BCH node

Pickaxe talks to a Bitcoin Cash node over its JSON-RPC, as BCHN, bchd and
Knuth all offer it, and can read the chain over bchd's gRPC and Knuth's gRPC
or Cap'n Proto ([Interfaces](#interfaces)). The node gives the ASIC server its block templates, takes the
blocks it finds, and can be the source of GPU token jobs (PHOTON, ELECTRIC)
instead of a Fulcrum server. These calls follow Bitcoin Core's API, which
BCHN keeps; they are not a formal standard, so each node implements its own
set. This page lists every call Pickaxe makes, what it is for, and what BCHN
and Knuth answer.

Knuth was checked live, read-only, against Knuth 1.7.0 on Chipnet on
2026-11-27 (`live_knuth_answers_everything_pickaxe_asks_of_a_node` in
`src/node.rs`; see [Checking a node](#checking-a-node)).

## Calls

| Call | Pickaxe uses it for | BCHN 29.1 | Knuth 1.7.0 |
|---|---|---|---|
| `getblockchaininfo` | chain, sync state and tip | ✅ | ✅ |
| `getnetworkinfo` | the client's name; `relayfee`, the claim-fee floor | ✅ | ✅ |
| `getblockcount`, `getblockhash`, `getbestblockhash`, `getblockheader` | the tip and its blocks; the setup's chain check | ✅ | ✅ |
| `getblocktemplate` | ASIC block templates | ✅ | ✅ (its proposal mode is not used by mining) |
| `submitblock` | blocks the ASICs find | ✅ | ✅ |
| `getblock` (verbosity 2) | following the PHOTON baton through new blocks; ELECTRIC's spends | ✅ | ✅ inputs `txid`/`vout`, outputs `scriptPubKey.hex` and `tokenData` |
| `gettxout` | the PHOTON baton; the setup's "follows PHOTON" check; the block a confirmed transaction is in | ✅ | ✅ (new in 1.7.0) |
| `getrawtransaction` | a transaction's bytes | ✅ | ✅ with the block hash: Knuth keeps no transaction index by design, so Pickaxe finds the block first (through `gettxout` or recent blocks) |
| `getrawmempool` (verbose: `depends`, `spentby`) | a baton already spent in the mempool | ✅ | ✅ answers; its mempool was empty when checked |
| `getmempoolinfo` | `mempoolminfee`, the mempool's dynamic fee minimum | ✅ | ⚠️ leaves `mempoolminfee` out (k-nuth/kth#1085, open); Pickaxe then uses `relayfee`, the minimum such a node enforces |
| `sendrawtransaction` | claims and refunds | ✅ | ✅ |
| `scantxoutset` | finding the PHOTON baton on a first start with no known baton; an ELECTRIC fee pot's coins on a node-only setup | ✅ (also its own `tok(<category>)` scan object); bchd from gcash/bchd#796 on, when it runs with `--scantxoutset` | ❌ Method not found: requested as k-nuth/kth#1092, see [below](#scantxoutset-on-knuth) |
| ZMQ `zmqpubhashblock` | new blocks reach the ASICs at once | ✅ | ❌ no ZMQ: the ASIC server asks the node for its tip about every 250 ms instead |

`testmempoolaccept` is not used by Pickaxe (Knuth master has it since
k-nuth/kth#867).

## What each node can do with Pickaxe

| | BCHN 29.1 | Knuth 1.7.0 |
|---|---|---|
| ASIC mining (Solo, Public Solo Endpoint, the Pool modes) | ✅ | ✅ |
| GPU tokens with a Fulcrum server for the first start (the default) | ✅ | ✅ the baton is then followed through the node |
| GPU tokens from the node alone, with no Fulcrum server at all | ✅ | ❌ until Knuth has `scantxoutset` |
| ELECTRIC's fee pot read from the node alone | ✅ | ❌ until Knuth has `scantxoutset` |
| Templates from the node's own SV2 Template Provider | — (BCHN has none) | waits for Knuth's Noise transport (k-nuth/kth#807): Pickaxe takes templates over encrypted links only |

## Interfaces

The node URL's scheme picks the interface. Nothing else is set: the setup's
search checks the usual fixed ports and finds each of these by itself; a node
on a custom port (such as a bchd with a custom `grpclisten`) needs its URL
entered manually (`bchd.conf` supplies the fallback port only after discovery
reaches a usual port).

| URL | Interface | Node |
|---|---|---|
| `http://HOST:PORT` or `https://` | JSON-RPC | BCHN, bchd, Knuth built with `rpc=jsonrpc` |
| `grpcs://HOST:8335#rpc=8334` | gRPC over TLS | bchd |
| `grpc://127.0.0.1:8332` | gRPC, plain text | Knuth built with `rpc=grpc` |
| `capnp://127.0.0.1:8332` | Cap'n Proto, plain text | Knuth built with `rpc=capnproto` |

Pickaxe follows Knuth's rules for its interfaces:

- One table, below, says how each interface answers each call Pickaxe
  makes. It is `node::interface::METHODS` in the code, and a test keeps this
  page equal to it.
- Nothing falls back by itself. A call an interface does not answer fails
  with "METHOD is not offered over INTERFACE: it needs the node's
  JSON-RPC". The one way around it is written in the URL: a gRPC URL that
  names its node's JSON-RPC port (`#rpc=8334`) sends those calls there. A
  node that answers "unimplemented" for a call is treated the same way:
  Knuth is bringing every JSON-RPC method to its gRPC and Cap'n Proto
  (k-nuth/kth#890), and a Pickaxe that has learned a newer call still works
  with an older Knuth.
- One login. Knuth's gRPC and Cap'n Proto take the same login as its
  JSON-RPC: its cookie (saved for the node, or `PICKAXE_NODE_RPC_COOKIE`),
  or `PICKAXE_NODE_RPC_USER` and `PICKAXE_NODE_RPC_PASSWORD`.
- Plain text stays on one computer. Knuth's gRPC and Cap'n Proto listen
  only on loopback, and Pickaxe sends a login over them only to this
  computer. Reach another computer's Knuth through an SSH tunnel, or use its
  JSON-RPC.
- Mining needs JSON-RPC on every node. Block templates and block
  submission are not in bchd's gRPC or Knuth's gRPC and Cap'n Proto, so
  ASIC mining uses `getblocktemplate` and `submitblock` over JSON-RPC (on
  bchd through `#rpc=`). A bchd on this computer gets `#rpc=` from its
  `bchd.conf`; another computer's needs it from you, because bchd sets its
  two listeners independently and the port below its gRPC one is not
  necessarily its JSON-RPC one.
- Replies have a size limit. A block, a full template, the mempool and a UTXO
  scan may take 4 GiB, because the block size limit follows ABLA and has no
  fixed top. Every other JSON-RPC reply may take 64 MiB. A larger reply is
  refused, so a faulty node cannot fill the memory with a small call.
- A search is not a login. The setup probes an address only to see what
  answers. Until you confirm a bchd certificate's fingerprint, a probe sends
  no password or token from the environment; it does read `bchd.conf` for
  local logins, which cannot leave this computer.

### bchd with nothing to set up

bchd makes its own TLS certificate (`rpc.cert`), which no system check
accepts.

- bchd on this computer: Pickaxe reads `rpc.cert` from bchd's folder
  (`~/.bchd` on Linux, `~/Library/Application Support/Bchd` on macOS,
  `%LOCALAPPDATA%\Bchd` on Windows) for each connection and accepts that
  certificate. It reads `rpcuser`, `rpcpass` and `grpcauthtoken` from
  `bchd.conf` there, checked per transport (`rpclisten` for JSON-RPC,
  `grpclisten` for gRPC) and sent only over TLS verified strictly against that
  local `rpc.cert` pin (not over plain HTTP or system-CA fallback): a transport
  it names listens only where it says, and one it does not name keeps bchd's
  defaults (JSON-RPC 8334, 18334 and 48334, gRPC 8335, 18335 and 48335). A
  listener that is not in `bchd.conf` is therefore not assumed to be bchd's:
  the login would reach whatever holds that port. If `bchd.conf` is there but
  cannot be read, no JSON-RPC port is assumed and the gRPC URL carries no
  `#rpc=`: the certificate on disk says which bchd answered, not which ports it
  listens on.
- bchd on another computer: the setup's search reads the certificate bchd
  shows and saves its SHA-256 in the URL,
  `grpcs://192.168.1.20:8335#cert-sha256=HEX&rpc=8334`, and shows it.
  Compare it with `openssl x509 -in rpc.cert -noout -fingerprint -sha256` on
  that computer. A certificate that changes later is refused, as SSH
  refuses a changed host key. The part after `#` is never sent to the node.
- A gRPC token for a bchd on another computer: `PICKAXE_NODE_GRPC_TOKEN`.
- bchd's gRPC has no header count, so a bchd reached over gRPC counts as
  syncing while its tip is more than a day old.

### How each interface answers

Every answer is shaped as BCHN's JSON-RPC answer, so the rest of Pickaxe
reads one form. Blocks and transactions come as bytes and are decoded by
Pickaxe, CashTokens included. "—" is a call the interface does not answer.

| JSON-RPC method | bchd gRPC | Knuth gRPC | Knuth Cap'n Proto |
|---|---|---|---|
| `getblockchaininfo` | `GetBlockchainInfo`; syncing while the tip is over a day old | `GetChainInfo` | `getChainInfo`; the network by its fork block |
| `getblockcount` | `GetBlockchainInfo` | `GetChainInfo` | `getChainInfo` |
| `getbestblockhash` | `GetBlockchainInfo` | `GetChainInfo` | `getChainInfo` |
| `getblockhash` | `GetBlockInfo` by height | the network's fork block by its hash; other heights walk back from the tip, at most 16 blocks | the network's fork block by its hash; other heights walk back from the tip, at most 16 blocks |
| `getblockheader` | `GetBlockInfo` by hash | `GetBlock`, its header | `getBlock`, its header |
| `getblock` | `GetRawBlock`, decoded by Pickaxe | `GetBlock`, decoded by Pickaxe | `getBlock`, decoded by Pickaxe |
| `getrawtransaction` | `GetRawTransaction` | a mempool transaction by its txid; a confirmed one from the block the caller names (Knuth keeps no transaction index, k-nuth/kth#904) | a mempool transaction by its txid; a confirmed one from the block the caller names (Knuth keeps no transaction index, k-nuth/kth#904) |
| `gettxout` | `GetUnspentOutput` | — | — |
| `getrawmempool` | `GetMempool` with its transactions, linked by Pickaxe (bchd v0.22.2 omits arrival times) | — | — |
| `getmempoolinfo` | — | — | — |
| `sendrawtransaction` | `SubmitTransaction` | — | — |
| `getnetworkinfo` | — | — | — |
| `testmempoolaccept` | — | — | — |
| `scantxoutset` | `ScanTxOutSet` | — | — |
| `getblocktemplate` | — | — | — |
| `getblocktemplatelight` | — | — | — |
| `submitblock` | — | — | — |
| `submitblocklight` | — | — | — |
| `validateblocktemplate` | — | — | — |

## scantxoutset on Knuth

BCHN's `scantxoutset start [descriptors]` scans the whole UTXO set for the
given scripts (`raw(<hex>)`, `addr(<address>)`, and BCHN's own
`tok(<category>)`). It answers `success`, `searched_items`, `unspents` (each
with `txid`, `vout`, `scriptPubKey`, `amount`, `height` and, for CashTokens
outputs, `tokenData`), `total_amount` and, when tokens are found,
`token_total_amounts`. BCHN leaves out the top-level `height` and
`bestblock` that Bitcoin Core has, and Pickaxe accepts either form.

Pickaxe calls `scantxoutset start ["raw(<PHOTON covenant locking bytecode>)"]`
on a first start, and picks the unspent whose `tokenData` has PHOTON's
category and a mutable NFT. After that it follows the baton through the
mempool and new blocks, and scans again only as a last resort (more than 144
blocks behind, or the baton lost). Knuth can already walk its UTXO set, so
the call is a whole-set pass with no new index, as on BCHN. It is
requested as k-nuth/kth#1092, an RPC for the node's own operator (row 47
of k-nuth/kth#773, which tracks Knuth's JSON-RPC gaps).

## Checking a node

- `pickaxe stratum-v2 check-node --chipnet --node-rpc URL` checks the node and
  a full block template without mining.
- The setup's BCH node list checks every saved node and says whether it
  follows PHOTON.
- The full read-only check above runs with
  `PICKAXE_KNUTH_RPC=http://USER:PASSWORD@HOST:PORT cargo test --lib -- --ignored live_knuth_answers_everything_pickaxe_asks_of_a_node --nocapture`.
  It sends nothing that changes the node: submission and broadcast are
  tried with invalid data only.
- The reads of any interface (a gRPC or Cap'n Proto node included) are
  checked with
  `PICKAXE_LIVE_NODE_URL=URL PICKAXE_NODE_RPC_COOKIE=PATH cargo test --lib -- --ignored live_node_reads_over_any_interface --nocapture`.
  It was run on 2026-12-13 against Knuth 1.11.0 on Chipnet built with
  `rpc=grpc` (plain, and behind a TLS terminator with a self-signed
  certificate pinned by the URL) and with `rpc=capnproto`; bchd's gRPC is
  covered by the unit tests in `src/node/grpc.rs`, not yet live.

## Started by a node

A node's own MINE button (BCHN Dirty's `src/qt/pickaxelauncher.cpp`) starts
the window on that node:

```
pickaxe-gui gui --start --network mainnet|chipnet \
  --node-rpc http://127.0.0.1:RPCPORT --node-zmq tcp://127.0.0.1:PORT|off \
  --source node [--address PAYOUT]
```

with `PICKAXE_NODE_RPC_COOKIE` naming the cookie of the node, or with
`PICKAXE_NODE_RPC_USER` and `PICKAXE_NODE_RPC_PASSWORD` when the node takes
`-rpcuser` and `-rpcpassword` and writes no cookie. A node that reaches the
internet through a SOCKS5 proxy also sets `PICKAXE_PROXY`, so update checks
and downloads go through it too ([updates](updates.md#through-a-proxy)). Every mode then
mines on that node: ASIC Solo and P2Pool v2 take its templates and block
notices, and GPU tokens follow the baton through it instead of Fulcrum. Native
SV2 miners on the home network point at port 3336; SV1 ASICs point at the
built-in SV1-to-SV2 translator on port 3333, which translates them to Stratum
V2. The node and source win over a saved profile's; the
payout only fills a first profile, and the miner can change it in the setup.
`--start` starts the profile last started, so after the first Start each
click mines at once; with no profile yet, the setup opens for the miner to
choose the mode. `a_nodes_mine_button_hands_the_window_its_node` in
`src/main.rs` pins this command line.

### The always-on P2Pool service

A node can also run P2Pool for as long as the node runs, without the window.
BCHN Dirty's "Run P2Pool" starts the same `pickaxe-gui` this way:

```
pickaxe-gui stratum-v2 serve --own-p2pool --service \
  --network mainnet|chipnet --node-rpc http://127.0.0.1:RPCPORT \
  --node-zmq tcp://127.0.0.1:PORT|off --source node [--address PAYOUT]
```

- **Environment:** the node's login as above (`PICKAXE_NODE_RPC_COOKIE`, or
  `PICKAXE_NODE_RPC_USER` and `PICKAXE_NODE_RPC_PASSWORD`), `PICKAXE_PROXY`,
  and `PICKAXE_HOST_ADDRESS` and `PICKAXE_HOST_FEE` when set. For a Tor-only
  node also `PICKAXE_P2POOL_ONLYNET=onion`, `PICKAXE_TOR_CONTROL=HOST:PORT`
  and, when the node has one, `PICKAXE_TOR_PASSWORD`
  ([P2Pool](p2pool.md#finding-other-p2pool-servers), "Tor-only").
- **The server:** the saved ASIC setup's ports and fallback pools, passed
  as the window passes them, so devices keep the address the window gave
  them: SV1 3333 on every interface when none is saved, and SV2 3336 too
  for a public pool. Your own P2Pool binds SV1 alone. A saved ASIC pool with its own P2Pool
  stays a public pool with its fee, fee address and name; any other setup
  runs your own P2Pool for your devices. Without `--address` the configured
  payout address is used.
- **One owner:** the service holds `p2pool/owner.lock`. When another
  Pickaxe already runs P2Pool in that folder, it exits with 73 at once. The
  window started while the service runs shows the service instead of
  starting a second server.
- **Status:** one line `pickaxe-status <json>` on stdout on every change,
  and at least every 60 seconds; the same JSON is saved as
  `p2pool/service-status.json`. Nothing else goes to stdout; log lines go
  to stderr, one per event.

  ```json
  {"pickaxe":"0.0.9","p2pool":"v0.0.2-alpha","signed":true,"state":"running","auto_update":true,"last_update":"Updated P2Pool v0.0.1-alpha to v0.0.2-alpha"}
  ```

  `state` is `starting`, `running`, `updating`, `rolled-back` or
  `stopping`. `p2pool` is `null` until P2Pool is installed. `auto_update`
  is true when both `pickaxe p2pool set --auto-update` and
  `pickaxe update set --auto-update` are on.
- **Updates:** P2Pool updates in the background as "Live updates" in
  [P2Pool](p2pool.md#live-updates) says. Pickaxe checks for itself every 10
  minutes ([updates](updates.md#started-by-a-node)); once a new version is
  installed and nothing blocks it (the window or a miner open, or a claim
  pending), the service exits with 75.
- **Stopping:** the service stops when the pipe on its stdin closes, or on
  SIGTERM or Ctrl+C. Only a pipe is watched: started with stdin on a
  terminal, `/dev/null` or a file (systemd, Start9, a shell), it runs until
  a signal stops it. It gives P2Pool 10 seconds after SIGTERM, so a node
  that waits 15 seconds before a kill leaves no P2Pool behind. On Linux,
  P2Pool also gets SIGTERM if Pickaxe is killed.
- **Exit codes:** 0 stopped on request, 73 another Pickaxe owns P2Pool, 75
  restart now into the new Pickaxe, any other (1) failed. BCHN Dirty
  restarts it after a failure with a growing pause, at once after 75, and
  not after 73.
- **No terminal:** started from a desktop with stdin and stdout on pipes,
  it never reopens in a terminal window.

`cli_parses_the_c2_service_command_line` in `src/cli.rs` pins this command
line, and the tests in `src/stratum_v2/service.rs` pin the status, the exit
codes and the stdin rule.

# Job Declaration (miners' own templates)


SV2 Job Declaration lets a miner choose the transactions in the blocks they
mine while still mining at a pool: the miner's own node builds the template,
and the pool checks that the coinbase still pays what the pool requires.
Pickaxe has both sides, in both of the spec's modes:

- **Full-Template**: the miner declares each template with its transactions.
  The pool's node checks it, and the pool sends the miner's blocks to its own
  node too. This is the mode SRI-style clients use.
- **Coinbase-only**: the miner declares only the coinbase. The pool never
  sees the transactions, and only the miner's node submits the blocks.

A Pickaxe pool accepts both modes. BCH P2Pool requires the preparation adapter
described below because its coinbase pays a share-chain window rather than one
miner. Bitcoin-only JD servers still require their own compatible BCH validation
path.

### Who works with whom

| Client → pool | Works | How it is known |
|---|---|---|
| Pickaxe → Pickaxe pool | Yes, both modes | Loopback tests on both sides |
| SRI's JD client (`jd-client`, fed by a BCH template provider) → Pickaxe pool | Expected, Full-Template | Its BIP141 bytes are stripped (below) and it keeps Pickaxe's tokens opaque, as the spec says; tested with SRI-shaped declarations, not yet with SRI's binary |
| Pickaxe → SRI's or ckpool's JD server | No | Those servers need Bitcoin Core's IPC, which BCH nodes lack |

SRI's job factory gives every coinbase BIP141's marker, flag and one 32-byte
witness item, so its declarations carry them. A Pickaxe pool takes such a
declaration without them (a BCH block cannot carry a witness, and the txid
never covered it) and refuses any other witness as "segwit coinbase". A
zero-value witness-commitment `OP_RETURN` in its outputs is allowed, like any
output the payout rule does not count.

## Turning it on

Job Declaration needs a public pool, where each miner's blocks pay their own
address:

```text
pickaxe_miner stratum-v2 serve --config pool.json --listen 0.0.0.0:3336 \
  --sv1-listen 0.0.0.0:3333 --public --pool-fee 1 --accept-job-declaration
```

`--accept-job-declaration` alone accepts both modes; `full` or `coinbase`
accepts one. It is off by default. It shares the pool's SV2 port and key: a
client pins one key for both of its sessions. In the setup (Run a pool, ASIC,
Public Solo Endpoint) the **Miner templates** row under Advanced sets it: off, full template
and coinbase only, full template only, or coinbase only.

With Full-Template, the pool's first node checks declared templates with
BCHN's `validateblocktemplate`; a node without that call (such as Knuth)
leaves the structural checks only, and the dashboard says "structural only".
Blocks found on declared templates are saved in `<config>.sv2-jd-blocks.json`
(owner-only) until the pool's node answers.

The overview shows a line such as "Job Declaration clients 1 · 3 tokens · 2
declared (1 missing-transaction rounds, 1 checked: validateblocktemplate) ·
2 custom jobs · 0 refused · 1 blocks · pool's node: 1 accepted / 0 pending /
0 rejected". The status file's `jd_server` has the same counts, never an
identity, a token or an address.

## Tokens and channels (both modes)

| Session | Client sends | Pool answers |
|---|---|---|
| Job Declaration | `SetupConnection{protocol 1, flags}`: flag bit 0 asks for Full-Template, bit 0 clear for Coinbase-only | `Success`, or `Error`: Full-Template at a Coinbase-only pool is `unsupported-feature-flags`, Coinbase-only at a Full-Template pool is `missing-declare-tx-data-flag` (as SRI answers) |
| Job Declaration | `AllocateMiningJobToken{user_identifier, request_id}` | `Success{request_id, token, coinbase_outputs}` |
| Mining | `SetupConnection{protocol 0, flags 0x06}` (work selection, version rolling) | `Success` |
| Mining | `OpenExtendedMiningChannel{user_identity, min_extranonce_size 16}` | `Success{extranonce_prefix 16 bytes, extranonce_size 16}`, and no job of the pool's |

- The `user_identifier` is the miner's payout address, as their mining
  username is at a public pool (an optional `.worker` suffix is allowed),
  optionally followed by `,donation=<percent>`, the miner's own donation
  (0 to 100% in 0.5% steps; see [merge-mining.md](merge-mining.md#the-login-option)).
  The token's donation rate is the higher of that choice and the pool's
  setting; the fee stays the pool's. One that is not an address, or a malformed
  donation, ends the Job Declaration session, because the spec has no error
  message for it.
- `coinbase_outputs` names the outputs the coinbase must carry, each worth 0
  in the message: the miner's own script first (the spec's pool payout
  output), then the pool's fee, then the Pickaxe donation. Outputs whose rate
  is 0 are left out.
- A connection may allocate 20 tokens a minute; more are answered late, never
  dropped. A token lives 10 minutes (an hour once declared), works once, and
  only on a channel whose user identity is the same address. A closed Job
  Declaration session's tokens go with it.
- A work-selection connection's extended channels are custom-only: 16
  extranonce prefix bytes and 16 rollable bytes, and only the client's own
  jobs. Its standard channels are refused with
  `standard-channels-not-supported-for-custom-work`.
- The pool's next parent revokes the client's custom jobs on the old one;
  shares on them are `stale-share`.

## The Full-Template flow

| Session | Client sends | Pool answers |
|---|---|---|
| Job Declaration | `DeclareMiningJob{request_id, token, version, coinbase_tx_prefix, coinbase_tx_suffix, wtxid_list, excess_data}` | `ProvideMissingTransactions{request_id, positions}` for transactions its node lacks, or `Success{request_id, new token}`, or `Error{code, details}` |
| Job Declaration | `ProvideMissingTransactions.Success{request_id, transactions}` | the next round, `Success` or `Error` |
| Mining | `SetCustomMiningJob` with the new token | `Success{job_id 0x8000_0001, …}` or `Error{code}` |
| Mining | `SubmitSharesExtended` | `SubmitShares.Success` or `.Error` |
| Job Declaration | `PushSolution{extranonce, prev_hash, nonce, ntime, nbits, version}` on a block | nothing; the pool saves and submits the block |

- `coinbase_tx_prefix` runs up to the whole extranonce (the channel's 16-byte
  prefix and the 16 rolled bytes), `coinbase_tx_suffix` from the input's
  sequence. `wtxid_list` holds the transaction ids (BCH has no witnesses) in
  canonical order. `excess_data` is empty, or, when output 0 is a merge-mining
  root, the disclosure of its token leaves (below).
- A Full-Template session's frames may take 16 MiB each way. Without BCH
  large templates a declaration lists up to 65,535 transaction ids (SV2
  counts them in 16 bits), and a reply carries every missing transaction
  asked for in one frame. With them ([Extensions](#extensions)) only the
  block size limit bounds a declaration. A Coinbase-only session keeps a
  device's 1 MiB.

### What the pool checks on `DeclareMiningJob`

| Check | Error code |
|---|---|
| more than 30 declarations a minute on the connection | `invalid-job` |
| the token is not one this connection allocated, is spent, expired or already declared | `invalid-mining-job-token` |
| the pool has no template now | `stale-chain-tip` |
| a segwit coinbase, a version other than 1 or 2, a script over 100 bytes, an extranonce outside 1 to 32 bytes, malformed outputs, or under 65 bytes | `invalid-coinbase-tx` |
| the input is not one null input | `invalid-coinbase-tx-input` |
| the script does not start with the pool's height: the block before or after the pool's (a race at a new block) | `stale-chain-tip` |
| any other height | `invalid-coinbase-tx` |
| the outputs break the payout rule below | `invalid-coinbase-tx` |
| a merge-mining root without its leaves in `excess_data`, or leaves that do not make the root, name an unknown token or one without split support, or do not pay the miner, the donation and the pool's fee (see [Merge-mined tokens](#merge-mined-tokens-under-job-declaration)) | `invalid-coinbase-tx` |
| the transaction ids are not in canonical (CTOR) order, or more than a block of the pool's size limit holds (`size_limit / 65`) | `invalid-job` |
| `version` differs from the pool's outside the version-rolling bits | `invalid-job` |
| a reply without the transactions asked for (with 0x4C54, without at least the first of them), or a provided transaction that is malformed, a coinbase, or not the one asked for | `invalid-job` |
| a request for missing transactions unanswered for 30 seconds | `missing-txs` |
| the pool already holds as many declared transactions as it allows (below) | `internal-error` |
| the block would exceed the pool's block size | `invalid-job` |

Missing transactions are looked up in the pool's current template, its two
previous ones and the transactions clients provided lately, then asked for
until every one has arrived. No count of rounds bounds a declaration: every
reply carries at least one transaction, and each restarts the 30-second
wait.

- Without BCH large templates the pool asks for 2,048 at a time, since one
  frame must carry the whole reply. With them it asks for up to 65,535 at a
  time ([Extensions](#extensions)).
- A declaration lists at most `size_limit / 65` transactions. 65 bytes is
  BCH's smallest transaction since Upgrade 9, and `size_limit` is the
  current template's block size limit, which follows ABLA. The transactions
  found may not pass that size limit.
- Declared transaction memory follows the block size limit too. Across all
  connections, pending declarations may hold two blocks at the current
  template's size limit, and at least 64 MiB: their ids (32 bytes each) and
  the transactions revealed for them. The transactions clients provided are
  kept within the same bound.

Details never name an address.

### The node check

With every transaction in hand, the pool builds the block (a zero extranonce,
nonce 0) and its node checks it with `validateblocktemplate`, which checks
everything but the proof of work: the parent, the merkle root, CTOR, the
coinbase's value and every transaction's inputs.

- It runs on the connection's first declaration on each parent, then at most
  once a minute, and always when the client had to provide a transaction (one
  the pool's node has never seen). Other declarations pass on the structural
  checks above.
- At most 4 checks run at once across the pool; a declaration waits up to 20
  seconds for one, then gets `internal-error` ("validation busy"). A node that
  cannot be asked gives `internal-error` ("validation unavailable").
- A refusal that only means a race at a new block ("does not build on chain
  tip", an unknown parent, `bad-cb-height`, `prev-blk-not-found`,
  `inconclusive-not-best-prevblk`, `time-too-old`, `time-too-new`) is answered
  `stale-chain-tip`; any other is `invalid-job`. Either way `error_details`
  carries the node's reason verbatim. SRI clients fall back on any other
  error, so a race must not look like one (ckpool maps them the same way).

### `SetCustomMiningJob` on a declared token

The job must be exactly the one declared:

| Check | Error code |
|---|---|
| the token is not a declared one for this channel's address, or its job is gone (the connection keeps its last 8) | `invalid-mining-job-token` |
| `prev_hash` is not the declared parent, or the pool has moved on | `stale-chain-tip` |
| `nbits` differs | `invalid-nbits` |
| `version` differs outside the version-rolling bits | `invalid-version` |
| `ntime_start` before the pool's minimum, or past the future-time limit (7,200 s ahead, 720 s once Faster Blocks is active) | `invalid-ntime-start` |
| on Chipnet, `ntime_start` past the parent's time plus 1200 s on normal bits, or at or before it on the limit's bits while ASERT gives other bits | `invalid-nbits` |
| the coinbase version, prefix, sequence, outputs or locktime differ from the declaration | `invalid-coinbase-tx-version`, `invalid-coinbase-prefix`, `invalid-coinbase-tx-input-n-sequence`, `invalid-coinbase-tx-outputs`, `invalid-coinbase-tx-locktime` |
| the merkle path is not the declared transactions' | `invalid-merkle-path` |
| the declared extranonce is not the channel's 16 bytes plus 16 | `invalid-coinbase-tx` |

An allocated token from a Full-Template connection that has not been declared
gets `job-not-yet-validated`.

### Blocks

A block on a declared job is whole: the pool saves it in the JD journal, then
its node gets it, retried until the node answers. It reaches the pool either
as a share on the custom job or as the client's `PushSolution`, which the pool
matches by proof of work against the connection's last 8 declared jobs; one
block per parent is saved, and a solution no job matches is only counted (so
is, on Chipnet, one more than 20 minutes after the parent on normal bits, or
at or before then on the limit's bits while ASERT gives other bits, which
the node would refuse). The
dashboard lists the block with the node's answer.

## The Coinbase-only flow

The client sets its job with the allocated token itself: `SetCustomMiningJob`
on the mining session, with no declaration. Its coinbase is: version (1 or 2)
‖ one input with the null prevout ‖ a script of `coinbase_prefix`, the
channel's 16-byte prefix and 16 rollable bytes (at most 100 bytes) ‖
`coinbase_tx_input_n_sequence` ‖ `coinbase_tx_outputs` ‖
`coinbase_tx_locktime`. Its merkle root folds the coinbase's hash up
`merkle_path`.

### What the pool checks on `SetCustomMiningJob`

| Check | Error code |
|---|---|
| work selection not negotiated, or the pool does not accept Job Declaration | `jd-not-supported` |
| not a custom-only channel | `invalid-channel-id` |
| `prev_hash` is not the pool's current parent | `stale-chain-tip` |
| `nbits` differs from the pool's | `invalid-nbits` |
| `version` differs outside the version-rolling bits | `invalid-version` |
| `ntime_start` before the template's minimum, or past the future-time limit (7,200 s ahead, 720 s once Faster Blocks is active) | `invalid-ntime-start` |
| on Chipnet, `ntime_start` past the parent's time plus 1200 s on normal bits, or at or before it on the limit's bits while ASERT gives other bits | `invalid-nbits` |
| the prefix does not start with the minimal BIP34 height push, or the script would exceed 100 bytes | `invalid-coinbase-prefix` |
| the coinbase version is not 1 or 2 | `invalid-coinbase-tx-version` |
| the coinbase would be under 65 bytes | `invalid-coinbase-tx` |
| the coinbase would be over 1,000,000 bytes | none: the connection closes |
| the token is unknown, expired, spent, forged or another identity's | `invalid-mining-job-token` |
| the outputs break the payout rule below | `invalid-coinbase-tx-outputs` |

### Blocks

The pool never sees a Coinbase-only job's transactions, so it cannot build the
block: the client's node submits it. The pool lists it on the dashboard as
"submitted by the miner's node", never saves it in a journal, and does not
count its parent as solved, so the pool's own block on that parent is still
saved. Merge-mined token wins on custom jobs belong to the miner.

## The payout rule (both modes)

A custom job cannot rotate work the way the pool's own jobs do, so it pays
the whole donation and the whole pool fee in its coinbase, whatever the
pool's fee mode. With V the sum of the coinbase's outputs:

- D = V × donation, F = (V − D) × fee, both rounded down.
- The donation's script gets at least D, the fee's script at least F, and the
  miner's script something whenever V − D − F > 0. Amounts are summed per
  script, so a fee paid to the miner's own address needs the sum.
- Other outputs are the miner's own business and are allowed.
- Merge-mining: at most one commitment, as output 0, worth 0 and exact;
  tickets anywhere; with a commitment, fewer than 253 outputs.
- No output may carry CashTokens (a coinbase cannot create them).

At 1.5% donation and a 1% fee, a 312,500,000-satoshi coinbase pays the
donation 4,687,500, the fee 3,078,125 and the miner 304,734,375. The rates a
job must pay are fixed when its token is allocated.

## The PX v1 token

The spec leaves `mining_job_token` opaque. A Pickaxe pool's tokens carry the
rates a custom job must pay, so a Pickaxe client can build a coinbase the pool
accepts; other clients treat them as opaque, as the spec says. 26 bytes:

```text
0  2 "PX" | 2 1 version 01 | 3 2 donation_bps u16le | 5 2 fee_bps u16le
7  1 donation_output (index into coinbase_outputs, ff = none) | 8 1 fee_output (ff = none)
9  1 flags: bit 0 declared, bit 1 full-template connection
10 8 serial u64le | 18 8 secret (never logged)
```

Example, donation 1.50%, fee 1.00%, on a Full-Template connection:
`50 58 01 96 00 64 00 02 01 02 <serial 8> <secret 8>`. A client that is not
Pickaxe can follow the rule above only when it knows the rates, so its custom
jobs pass when the pool's fee and donation are both 0, or when it reads them
from the token.

## Mining at a pool with your node's templates

The client side runs your node and a local server, as solo mining does, and
declares each template to the first pool:

```text
pickaxe_miner stratum-v2 serve --config miner.json --sv1-listen 0.0.0.0:3333 \
  --upstream stratum2+tcp://POOL:3336/KEY --job-declaration
```

`--job-declaration` alone is Full-Template; `coinbase` declares the coinbase
only. In the setup (ASIC, Join a pool) the **Your templates** row under
Advanced sets it: off, full template or coinbase only. While it is on, the BCH
node row follows it, and Start asks for your node, a valid payout address and
no other username at the pool. A saved profile keeps the mode, and the
server's Advanced page names it; `stratum-v2 watch` shows the same state and
counts as the overview line below.

- The pool must be a Pickaxe pool that accepts Job Declaration: other pools'
  tokens are opaque, so their fee and donation cannot be known, unless the
  pool names the outputs itself (Requested Payout Outputs, see
  [Extensions](#extensions)).
- The identity at the pool is your payout address (the pool pays your blocks
  there); `--upstream-user` must be that address too.
- An uplink keeps a Job Declaration session and one work-selection channel at
  the pool, both pinned to the pool's key, and two tokens in hand. While it is
  active, the local server builds its jobs for the pool: the coinbase pays the
  pool's outputs (you, the pool's fee and the donation, as its tokens say) and
  its script carries the pool channel's prefix, then the job id, the lane of
  the device's channel and the device's 8 bytes, which are the 16 bytes the
  pool lets you roll.
- A pool that refuses 16 rollable bytes is asked once more for 8 (BCH P2Pool
  grants at most 8, the size its share chain stores). The compact layout
  then fits them: the job id's low 2 bytes, a 2-byte lane and 4 bytes for
  each device; more than 8 granted goes to zero padding after the job id.
  Devices learn their size when they connect, so on a compact pool they roll
  4 bytes: SV1 devices through the adapter get a 4-byte extranonce2, and an
  SV2 device asking for more than 4 is refused. A device connected on the
  other layout is disconnected at its next job and reconnects on this one.
- Full-Template: each template is declared with its transactions, the
  transactions the pool asks for are sent from the template, and the custom
  job is set with the declared token. A template over 65,535 transactions is
  not declared (unless the pool granted BCH large templates, see
  [Extensions](#extensions)), and a request for transactions that cannot fit
  one 16 MiB frame drops that declaration: shares on that template do not reach the
  pool, though its blocks still go to your node. Coinbase-only: each template
  is set with `SetCustomMiningJob` and an allocated token.
- Devices connect to the SV1 listener as usual; the SV1 adapter tries the
  local server first, then the pools' own jobs. Accepted shares that meet the
  pool's target go to the pool on the custom job; until the pool confirms a
  job, up to 256 wait. The local server never waits on the pool.
- A device mines at the pool's share target where that is easier than its
  own from vardiff, by at most 96 times (32 shares a second), and never
  easier than the device allows. Firmware sends only what meets its own
  target, so a harder one would keep shares from the pool that it credits: a
  P2Pool node pays a miner whose jobs are at its minimum in full only when
  every weak share arrives. A new target of the pool reaches the devices
  with their next job. Vardiff counts and estimates at its own target.
- Blocks: your node builds and submits them, after they are saved in
  `<config>.sv2-jd-blocks.json` (owner-only, apart from the solo block
  journal). With Full-Template the block also goes to the pool as
  `PushSolution`, so the pool's node gets it too.
- The pool name: `--pool-tag`, taken with `--upstream` only with
  `--job-declaration` (Join a pool in the setup has no Pool name row), is
  written into no coinbase here. It goes to the pool as given, with the BIP
  14 subversion of the node that built the template (its `getnetworkinfo`,
  asked once per node; empty for a node without one and for a Template
  Provider's templates), in each payout request (0x5052) and each
  P2Pool preparation (`--p2pool-prepare-api`), each cut to 255 bytes at a
  character boundary. A BCH P2Pool pool writes its coinbase tag from them
  after the script head, and the jobs carry the scriptSig it answers; a
  Pickaxe pool writes none.
- P2Pool ties a job token to the share its chain stood on, about ten seconds.
  A P2Pool preparation therefore sends only a token that came within the last
  second. It drops older ones, asks for new ones and waits up to a second. When
  none comes in that time, it tries again after a quarter of a second. A refresh
  so takes about three tokens from the pool.
- A refusal for a race at a new block (`stale-chain-tip`) only drops that
  template. The fourth other refusal in a row on one parent, a refused custom
  job, 5 rejected shares among the last 20 sent (not counting races at a new
  block), a failed link or a change in the pool's fee or donation makes the
  local server stop offering work, and devices move to the pool's own jobs.
- The uplink then tries the next pool in `--upstream` order (wrapping),
  after 30 seconds, then 60, 120 and 300 while failures follow each other; a
  session whose pool accepted custom jobs starts the count again. Devices come
  back by themselves once Job Declaration has been active for 30 seconds:
  their sessions at the pool end and the adapter takes them to the local
  server first.
- A new template on the same parent reaches devices only once the pool has
  accepted its custom job, so devices never mine work the pool may refuse; a
  new parent goes at once. Templates on one parent go to the pool at most once
  every 5 seconds, so refreshes do not spend the pool's limit of 30
  declarations a minute.
- The overview shows a line such as "Job Declaration at pool.example:3336
  (full-template): active · 12 custom jobs · 0 refused · 12 declared · 0
  dropped · 1 blocks pushed · 340 shares sent (338 accepted, 2 rejected) · 0
  fallbacks", and the status file's `jd_client` the same counts.
- The donation is paid in the coinbase, as the pool's rule requires, so there
  is no donation work under Job Declaration, and nothing is donated twice.
  Its rate is the one the pool's tokens carry. At a Pickaxe pool that is the
  higher of the pool's setting and the miner's own, which the client names
  after the login as
  `,pickaxe-donation=<percent>` (to the 0.5% step below, as of each
  session's start), or a `,donation=` the login names itself
  (`--upstream-user ADDRESS,donation=0.5`). A pool that refuses the option is
  asked again without it and applies its own setting. BCH P2Pool is never
  sent the option: its `donation=` is P2Pool's own donation.
- A pool token whose rates add to over 100% is refused (the client falls back
  to the pool's own jobs), so a bad token cannot break the payout math.

## Merge-mined tokens under Job Declaration


While tokens are merge-mined with Full-Template, every local job on the
pool's plan, the declared coinbase and the custom job's outputs carry the
commitment (format v2, docs/merge-mining.md) as output 0 before the pool's
outputs. The leaves bind the miner's own script (the pool's first output),
and their split is the token's donation and the pool's fee, both whole. The
client puts the leaves in `DeclareMiningJob.excess_data` (the `CTMD` v2
disclosure, [merge-mining.md](merge-mining.md#job-declaration-leaves-excess_data)),
and the pool rebuilds output 0's root from them and checks each leaf: a
registered token that verifies splits, paying the miner, with exactly the
donation and the fee. Coinbase-only cannot show the pool its leaves, so it
mines no tokens (the client says so, and the pool refuses a root on a custom
job). Wins are proven by the client, as in solo mining, and need nothing
from the pool. Only shares that meet the pool's target are sent to it: a
share that meets only a token's target stays with the client, which proves
and journals it. On Chipnet the hidden test token
rides it with `--merge-test-token 1000` beside `--job-declaration`; at a
pool without `--job-declaration` the server refuses the flag, as the pool
builds the blocks there. Connection info then reads "Merge-mined tokens: on
while your templates are mined".

## Extensions

A Job Declaration connection negotiates two extensions that the Knuth node
speaks too, with RequestExtensions (0x0001) right after
`SetupConnection.Success`. Both are **experimental identifiers shared with
Knuth**, not in the SV2 extension registry; Pickaxe and Knuth use the same
identifiers and byte layouts (`src/stratum_v2/extensions.rs`, Knuth's
`docs/sv2.md`), 0x5052's with the coinbase tag fields that BCH P2Pool
defines (`docs/architecture/sv2-payout-extension.md` in
CyberAshven/BitcoinCash-p2poolv2). Integers are little-endian.

| Type | Name | Messages |
|---|---|---|
| 0x5052 | Requested Payout Outputs | `RequestPayoutOutputs` (0x00: request id, token, available payout value, height, previous hash, nbits, coinbase script head `B0_255`, operator name `STR0_255`, node subversion `STR0_255`), `.Success` (0x01: request id, flags with `EXACT_OUTPUTS` as bit 0, version, sequence, lock time, outputs, coinbase prefix `B0_255`), `.Error` (0x02: request id, error code), `PayoutOutputsStale` (0x03, empty); error code `stale-payout-outputs` |
| 0x4C54 | BCH large templates | `DeclareMiningJob.Transactions` (0x01: request id, `SEQ0_64K[U256]`), `ProvideMissingTransactions.Positions` (0x02: request id, `SEQ0_64K[U32]`) |

The pool (`--accept-job-declaration`):

- RequestExtensions after setup grants 0x5052 and 0x4C54. A Full-Template
  connection must ask for 0x4C54: a request without it gets
  `RequestExtensions.Error` requiring it, and the connection closes. On
  Coinbase-only a request for neither gets an Error requiring nothing. A frame of 0x4C54, 0x4D4D or 0x5052
  that was not granted, or one with the channel bit, closes the connection;
  other extensions' frames are discarded.
- `RequestPayoutOutputs` names a token the connection allocated. The answer
  has `EXACT_OUTPUTS`, version 2, sequence 0xffffffff, lock time 0 and the
  token's payout rule's outputs for the value asked (the miner, the pool's
  fee and the Pickaxe donation at the token's rates, in the allocation's
  order: the donation and the fee their whole shares, the miner the rest), so
  a declaration or custom job built from them passes the rule. Its coinbase
  prefix is the script head asked with: a Pickaxe pool writes no coinbase
  tag and does not read the names. The token is not spent. An unknown,
  spent, declared, expired or another connection's token is
  `invalid-mining-job-token`; a token allocated before the latest
  `PayoutOutputsStale`, or a height, parent or bits other than the pool's
  current template's, is `stale-payout-outputs`.
- When the pool's donation or fee setting changes, each connection granted
  0x5052 gets `PayoutOutputsStale`.
- `DeclareMiningJob.Transactions` pages join the `DeclareMiningJob` with the
  same request id: the declared list is the pages in order, then its own. A
  declaration may list as many of BCH's smallest (65-byte) transactions as a
  block of the pool's size limit holds (`size_limit / 65`, which follows
  ABLA). Pages past that are dropped and the declaration is refused.
- Its missing transactions are asked for up to 65,535 at a time: with the
  core request while every position fits a U16, past that with
  `ProvideMissingTransactions.Positions` (U32 positions in the whole list,
  pages first). A reply that carries only the first of the transactions
  asked for is taken and the rest asked for again, for as long as each reply
  carries one. There is one request at a time per declaration.

The client (`--job-declaration`):

- Right after the JD setup it asks for 0x5052 and 0x4C54. A session whose
  coinbase P2Pool prepares (`--p2pool-prepare-api`) asks for 0x4C54 alone:
  its outputs come from the preparation, and a P2Pool node ends a Job
  Declaration connection that takes a token without 0x4C54.
- In Full-Template a pool that does not grant 0x4C54 ends the session (the
  fallback). In Coinbase-only no answer within twice the time the setup took
  (at least 250 ms, at most 10 seconds), or a pool that closes the
  connection on the request (as Pickaxe pools did before), is not a refusal:
  that JD connection is closed and one new connection sets up without
  asking. A refusal leaves both off, and the coinbase is built as without
  them. A required extension the client does not implement ends the session
  (the fallback).
- With 0x5052 each template's coinbase is prepared before devices get it
  (the preparation P2Pool's coinbases use): the client takes a held token,
  sends `RequestPayoutOutputs` with the template's revenue, height, parent,
  bits, the coinbase script head (the height push and the node's flags) and
  the names of the pool name bullet in
  [Mining at a pool with your node's templates](#mining-at-a-pool-with-your-nodes-templates),
  and builds
  the coinbase from exactly the returned outputs, version, sequence, lock
  time and coinbase prefix (the scriptSig before the extranonce: the head,
  then whatever the pool wrote, such as BCH P2Pool's coinbase tag), checked
  as Knuth checks them (no other flag, version 1 or 2, a final lock time,
  outputs within the token's reservation, without token data, paying the
  whole revenue); a prefix that does not start with the head sent is a
  malformed answer. The declaration and the custom job carry that coinbase.
  A pool whose tokens are opaque can then be mined too.
- One exception: a Full-Template template that merge-mines tokens at a
  Pickaxe pool builds its outputs from the token's rates with the commitment
  as output 0, as without the extension, because exact outputs leave no room
  for it. Elsewhere under exact outputs tokens are not merge-mined, and the
  client says why.
- `PayoutOutputsStale` drops every token held (new ones are allocated); an
  answer on a token from before it asks again with a fresh one, at most 8
  times. The next template refresh declares on the new outputs.
  `stale-payout-outputs` on a fresh token (the pool's node is on another
  block) fails only that template, which is offered again within seconds;
  any other refusal, a malformed answer or no answer within 10 seconds falls
  back to the pool's own jobs.
- With 0x4C54 a template over 65,535 transactions is declared: full pages of
  65,535 ids go first, and `DeclareMiningJob` carries the last 1 to 65,535.
  Positions requests are answered like the core request, and a reply that
  cannot fit one frame carries the longest prefix that does.

## Not yet

- Job Declaration servers apart from the pools (`--jd-server`), and the
  client's own jobs when every pool is down.
- A live run against BCHN on Chipnet, and SRI's Job Declaration client against
  a Pickaxe pool.

## Public BCH P2Pool with your own BCH node


The optional **Your templates** setting now has three P2Pool choices: public
node jobs, a managed local P2Pool node, and a public P2Pool connection with your
own BCH node's templates required. The last choice saves both your node and the
public node's preparation URL with the profile. The managed node option remains
available without Job Declaration.

The public node must run a version with the read-only `/jd_prepare` API as well
as BCH SV2 Job Declaration. An older binary cannot supply this mode. For CLI
use, add `--job-declaration full-required --p2pool-prepare-api
https://POOL/jd_prepare` to the normal `stratum-v2 serve` configuration with its
upstream authority and a separately configured BCH node. `coinbase-required`
keeps the transaction list private. Generic Pickaxe pools also support these
required variants without the preparation API. Required modes do not append
pool-template fallback routes; a refused declaration waits or tries the next
configured JD pool. Preparation APIs use HTTPS, or literal loopback HTTP for a
local helper, and never follow redirects.

P2Pool constructs its exact PPLNS coinbase using the allocated token's anchor
and the selected block's difficulty and fee revenue. Pickaxe preserves its own
transaction set and merkle branch, checks the returned revenue, header layout,
12-byte extranonce and reserved auxiliary commitment, and submits standard SV2
Job Declaration messages. Each beneficiary's job is used only after the pool's
independent validation acknowledged it on that beneficiary's own session. Each
preparation has a distinct publication ID so a late share retains the job and
coinbase it actually hashed. An accepted same-parent job can continue during
refresh only for its original freshness lease. Reconnecting the personal
session revokes all readiness; reconnecting the donation session revokes only
donation readiness. Personal and donation declarations enter their queues
through one shared admission gate; if the donation's queue refuses the pair,
the miner's own declaration goes alone, and if the personal queue refuses it,
neither event reaches the pool and the publication ID is not consumed.

A preparation is `/jd_prepare` schema version 2: it sends the coinbase script
head (the height push and the node's flags) and the names of the pool name
bullet above (`operator_name`, `node_subversion`) in place of a whole prefix.
P2Pool writes its coinbase tag after the head and answers the scriptSig
before the extranonce (`script_prefix`); Pickaxe takes it only if it starts
with the head sent and is the returned coinbase's, and the declaration and
the custom job carry it. An answer of version 1 is refused. The job token goes
along unread, whatever its first byte: its layout is P2Pool's own and moves with
the share chain. The answer has to name the token's hash (`token_hash`).

P2Pool fixes how long the coinbase of a declared job may be when it gives out
the job token. Pickaxe therefore asks for each token under its login plus
`,max-coinbase=<bytes>`, with the shortest length among the SV1 devices that
are connected (the table is in [stratum-v2.md](stratum-v2.md), "Older ASICs and
long coinbases"), and under the plain login while there is none. When a device
comes that reads less, tokens asked for with a longer length are dropped, and
the current template is offered again for a shorter coinbase, once for each
length a job was asked for with. The option needs a P2Pool node of January 2027
or newer; an older node ignores it, and its jobs stay long.

Preparation runs off the thread that submits found blocks. Each helper request
has one 2-second deadline for the name lookup, connection, TLS and every read.
A failed preparation is offered again after 0.25, 0.5, 0.5, 1, 2, then every 5 seconds.
A new parent resets the wait to 0.25 seconds. When the pool answers a declaration
or custom job with `stale-chain-tip`, the uplink wakes the node thread to check
the local tip at once, and the job is offered again on the same schedule. The
personal and the donation session each keep their own wait: only an acceptance
in that session, a new session, a new parent or new `bits` start it over.
While a new job waits for preparation or for the pool's acknowledgement,
devices stay connected (keeping accepted same-parent work, or idle) until it is
accepted or its lease ends; they never receive pool-selected transactions.

As for other remote pools, the configured BCH donation is allocated as validated
mining work on a separately authorized donation channel. It never deducts from
other PPLNS participants' coinbase outputs. Both channels use the miner's own
transaction selection. Block-only and late shares keep their original recipient.
P2Pool's own operator cuts, when configured, are independent of this allocation.
At 0% no donation session is started, and no donation token or helper call is
spent. While the donation session is down or its preparation fails, the miner's
own work continues and donation work pauses without accruing a debt, so the
configured share holds whenever both sessions are up.

The Chipnet interoperability check used a separate P2Pool process and Start9
BCHN: Full-Template and Coinbase-only custom jobs were accepted for both
recipients at height 328754, without hashing or broadcasting a block. This
proves preparation and acknowledgement, not a live PPLNS reward or an ASIC run.
The dependency's 1,872 workspace tests passed; the Pickaxe regression and live
checks are recorded in the PR. The helper is introduced in
[the companion P2Pool change](https://github.com/CyberAshven/BitcoinCash-p2poolv2/pull/7);
public nodes need that implementation installed before this option can connect.
The five hostile-pool tests (one channel unit test and four loopback tests) run
against PR #217 are preserved on `wip/20261226-217-hostile-pool-tests`
(`b870587e`) and documented in
[jd-hostile-pool-tests.md](jd-hostile-pool-tests.md).

PHOTON/ELECTRIC GPU hash splitting is separate from BCH auxiliary proof-of-work.
No production BCH merge-mined CashToken is registered here. The P2Pool adapter
refuses Pickaxe's existing test-token proof format until a token-specific proof
adapter is validated; it never silently drops a requested commitment. The
P2Pool preparation API can represent an auxiliary root, tree size and nonce.

# Maintainer fee policy

PHOTON's BCH network fee is separate from the donation policy below. The miner
refreshes the connected Fulcrum's mempool minimum and any configured node's
minimum every 30 seconds, with a floor of 1 sat/byte. It rounds up by transaction
size and starts a new work generation when the rate changes. The reward keeps
700 sats; unused allowance stays in the baton. A rate exceeding the covenant's
1,500-sat total allowance stops new work rather than requesting user funding.
Older Fulcrum servers without `mempool.get_info` fall back to their advertised
relay minimum; they cannot expose a changing mempool floor through that method.

Edit `MiningToken::fee_policy` in `src/config.rs` to select a token's mode,
fee shares and payout addresses. This compiled policy is each token's
default: PHOTON's and ELECTRIC's 4% work share, and 1.5% for every token
added later (`donation::NEW_TOKEN_DONATION`). PHOTON's and ELECTRIC's default
is also their minimum, in every build (`TokenDonation::raised_to`). A miner
can raise it in 0.5% steps in the mining dashboard's Advanced settings (`a`,
then `d` for the donation), with `--token-donation PERCENT`, or in a saved
profile. Anything above the default is more of the work for the project's
donation address (`TokenDonation::work_shares`, `fee_policy_at`). A change
made while mining is saved with the session at stop and applies from the next
start (`RuntimeSnapshot::next_donation`); the running GPUs and rigs keep the
donation they started with. BCH and its merge-mined tokens keep their own policy
(`donation/bch.rs`): 1% by default and at least 1% in every build
(`MINIMUM_BPS`), one third mining work and two thirds the block reward.
Addresses are validated before mining; each network may use different recipients.
Do not edit the historical address/percentage constants used by legacy recovery.

`src/donation.rs` defines work, reward-split and hybrid modes. Shares are
configured in basis points. PHOTON currently uses a 4% work
fee without a reward split. In a hybrid, the reward split applies only to
personal-work wins; work-fee wins pay their selected destination directly.
Integer reward allocations always conserve the full amount, including rounding.

A payout adapter must implement the selected mode and prove its transaction
funding and covenant rules. PHOTON's direct two-output claim currently accepts
work fees only. Selecting a reward split or hybrid for it fails before hashing;
it does not silently request a deposit, batch rewards, or ignore the split.
Future tokens may select any supported mode independently. BCH coinbase payouts
and token claims remain different transaction builders. No ASIC proxy or new
token is enabled by selecting a fee mode.
ELECTRIC uses PHOTON's 4% work share and addresses; the hybrid proposed
for it first, and why it is not used, is in [electric-token.md](electric-token.md).

The work scheduler counts completed candidate hashes, not uptime, wins or peak
hashrate. It keeps its position across pauses, intensity changes, job updates and
key rotations, and randomizes the starting position. Each complete allocation
cycle implements the configured shares; short sessions have variance. The
recipient is committed before hashing. Changing recipients creates a fresh search
identity so returning to a recipient does not repeat its previous search.

A site hosting the browser miner may take a host fee of at most 10% of the
work. It is a fourth recipient, taken from the miner's share after the
donation. No host address leaves that share with the miner. A host may raise
the donation and cannot lower it. Anything above the default goes to the
project donation address, as `TokenDonation::work_shares` already does.
A site sets it with the `<pickaxe-miner>` tag's `host-address` and
`host-fee` attributes, or `mine()`'s `host` option ([embedding.md](embedding.md)).

The web engine, the WebAssembly build any page runs (a site such as vox.cash,
the `<pickaxe-miner>` tag, or Pickaxe's own page), has its own token-agnostic
donation policy, `web_token_policy`: on mainnet each token's full default
donation (4% for PHOTON and ELECTRIC, 1.5% for any token added later) goes to
the project donation address, with or without a host fee. The native apps keep
`fee_policy` and `electric::Deployment::donation_policy` at 2% + 2%. To share
a token's web donation with a collaborator, add `(token, address, bps)` to
`WEB_DONATION_COLLABORATORS` in `src/config.rs` (one entry per token, from 1 bps
up to that token's default). Sites that copied the engine pick up a change only
when they copy a new build.

A program that launches the desktop miner (such as a node's Mine button) may
set a host fee too (`src/donation/host.rs`): `PICKAXE_HOST_ADDRESS` and
`PICKAXE_HOST_FEE` (a percent), or `--host-address` and `--host-fee`, where
a flag wins over the environment. Both are needed, or neither. It is set at
each start and never saved, the miner cannot change it, and Advanced
settings list it read-only. It is at most 10% (`MAX_HOST_FEE_BPS`), always
out of the miner's share after the donation, and never lowers or touches the
donation or its minimums; it must leave the miner a share. The address is
checked for the session's network.

- Solo PHOTON (alone or in a hash split): the host is the fourth work
  recipient (`Policy::host`, `Schedule::with_host`) and its wins pay it
  directly. The runtime rebuilds each winner for an authorized recipient,
  the host included, and journals a host win as `direct_host`.
- BCH solo on the ASIC server, from your own node's templates: the host takes
  the pool fee's coinbase output (`PoolFee` in coinbase mode), its percent of
  what the donation leaves. Merge-mined tokens take it in their fee slot, as
  from a pool fee ([merge-mining.md](merge-mining.md)).
- ELECTRIC does not pay it: its pot's covenant pays only the miner and the
  two donation addresses (`pot_redeem`), so a host's win could not be claimed
  from the miner's pot.
- Everywhere else (a rig, a coordinator, a pool, joining a pool, P2Pool) it
  is not applied, and Advanced settings say `not used in this mode`.

The runtime independently rebuilds each winner for an authorized recipient and
journals the exact transaction before broadcast. Recovery uses those bytes even
if a later build changes recipient addresses. Journal versions 3 and 4 remain
readable; new direct rewards use version 5. Existing Chipnet local-key rewards
retain their previous recovery rules; new claims do not use that wallet.

A node that refuses a claim as not final yet (`non-BIP68-final`,
`bad-txns-nonfinal` or `non-final`: the baton it spends needs a confirmation)
has answered, and no server holds the claim. The runtime then writes
`<journal>.parent-not-final`, one line `<parent txid> <tip height>`, keeps its
connection, and sends the same bytes again once the tip is higher: on Fulcrum
after a block notice (or a read at most every 30 s), on a node after its tip
height, the one call made every 2 s while the claim waits, has moved. The
record is removed before every send, so a lost reply or a crash leaves the
claim attempted with an unknown outcome, which is never sent again and waits
for proof as before. The journal and `.parent-attempted` keep their format;
an older build ignores the record. A start with such a claim waits for the
block the same way and ends on Ctrl+C, keeping the journal.

Validation:

```powershell
cargo test --locked --all-features -- --skip if_cuda --skip if_wgpu --test-threads=1
cargo clippy --locked --all-targets --all-features -- -D warnings
cd tools/reward-policy-vm
npm ci --ignore-scripts --no-audit --no-fund
npm test
```

`npm test` runs the Rust direct-payout lifecycle and independently checks its
transactions in the BCH 2026 standardness and consensus VMs. With the live miner
stopped, the serial CUDA test also exercises recipient changes, job replacement,
pause/resume and intensity:

```powershell
$env:PICKAXE_DIRECT_GPU_PROOF = "$PWD/artifacts/direct-gpu-proof.json"
cargo test --locked --features rust-t2 search::tests::direct_work_fee_pays_each_recipient_across_controls_if_cuda_present -- --exact --nocapture --test-threads=1
node tools/reward-policy-vm/direct-reward.mjs "$env:PICKAXE_DIRECT_GPU_PROOF"
```

Create the `artifacts` directory first and build the Rust PTX for your GPU using
`tools/build-rust-kernels.ps1`. These offline checks do not claim a live-network
payout or a measured performance improvement.

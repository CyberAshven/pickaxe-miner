# Job Declaration hostile-pool tests (PR #217)

Record of the five hostile-pool tests (one channel unit test and four loopback tests) run while reviewing
[PR #217](https://github.com/CyberAshven/pickaxe-miner/pull/217) on 26 December
2026. The tests are preserved on the branch
`wip/20261226-217-hostile-pool-tests` at commit
`b870587ee7e50754e60e53bb04d8f1848e203782` (`src/stratum_v2/channel.rs` +56
lines, `src/stratum_v2/jd/client.rs` +533 lines).

## Provenance and relation to `dev`

- Tested parent commit: `bce45e4785d47858dbacfc950595d4f089bdc010` ("Mine
  declared jobs at the share target of the pool", the first commit of PR #217).
- Follow-up commit in PR #217: `a1ac9b76a5196d4636a561e95f9299f5c1b82560`
  ("Take a P2Pool job token of any layout under its preparation"), merged into
  `dev` as `853d0b57cdecef830864b8e25387494fca5a217d` on 26 December 2026.
- Subsequent merge on `dev`: PR #219
  (`2c84fd848fcd1e534149be2aed49157402a096f2`), merged into `dev` as
  `3a6404987f26c9ad310498e8341dc1597f3560ae` on 29 December 2026.
- Line numbers below refer to `dev` at
  `3a6404987f26c9ad310498e8341dc1597f3560ae`. Neither `a1ac9b76` nor PR #219
  changed `src/stratum_v2/channel.rs` or any line cited below before
  `token_for`. Commit `a1ac9b76` adjusted the comment (`src/stratum_v2/jd/client.rs:2171-2174`)
  and removed the token-format guard inside `token_for` (`2175-2177`), shifting
  `for_pool` up by two lines to `2482`. The 65-byte `[1; 65]` token used by
  `break_test_217_p2pool_extensions_hostile` passes both before and after
  `a1ac9b76`.

Why these tests remain on `wip/20261226-217-hostile-pool-tests` instead of
`dev`:

- They print diagnostic output (`println!`) rather than acting as silent unit
  tests.
- Two of them record behaviour still under discussion (keeping the uplink
  active silently on a zero target, and applying `POOL_FLOOR_CAP` on top of
  difficulty 1 during a Chipnet difficulty-1 block window).
- `break_test_217_rapid_set_target_starves_events` has a defect in its own mock
  pool and cannot prove miner starvation until that mock is corrected.

Keeping the commit on `wip/20261226-217-hostile-pool-tests` preserves the exact
reproducer without adding unfinished assertions to CI.

## Summary

| Test | File in `b870587e` | Scope | Recorded result on `bce45e47` |
| --- | --- | --- | --- |
| `break_test_217_hostile_targets_channel` | `src/stratum_v2/channel.rs` | Channel target math (`settle`, `retarget`, `drop_token_floor`, `share_work`, `expected_hashes`) | Passes |
| `break_test_217_zero_target_uplink` | `src/stratum_v2/jd/client.rs` | Loopback pool sending `[0; 32]` at channel open or via `SetTarget` | Passes |
| `break_test_217_rapid_set_target_starves_events` | `src/stratum_v2/jd/client.rs` | 700 ms alternating `SetTarget` burst during job 2 publication | Fails because the mock pool discards a read frame during the flood; says nothing about the miner until fixed |
| `break_test_217_target_transitions_and_before_confirm` | `src/stratum_v2/jd/client.rs` | Target moving `0x44 -> 0x22 -> 0x44` on confirmed job 1 and unconfirmed job 2 | Passes |
| `break_test_217_p2pool_extensions_hostile` | `src/stratum_v2/jd/client.rs` | 7 hostile `RequestExtensions` (`0x4C54`) replies across `CoinbaseOnly` and `FullTemplate` (14 cases) with `p2pool_prepare_api` set | Passes; no case hangs |

## Test-by-test breakdown

### `break_test_217_hostile_targets_channel`

File in `b870587e`: `src/stratum_v2/channel.rs`. Exercises five cases against
`diff_1 = compact_target(0x1d00ffff)` and
`hard_asic = compact_target(0x1a00ffff)` with an open device maximum of
`[0xff; 32]`:

1. Pool target `[0; 32]` on a `diff_1` device: `Channel::settle`
   (`src/stratum_v2/channel.rs:595-660`) returns `false` and keeps
   `ch.target == diff_1` because `[0; 32]` is harder than `target`, so
   `!meets_target(&floor, &target)` is false (`channel.rs:647`).
   `share_work(&[0; 32])` returns `u64::MAX` (`channel.rs:1071-1081`, no
   division by zero because the denominator adds 1), and
   `expected_hashes(&[0; 32])` (`src/stratum_v2/telemetry.rs:57-60`) is finite.
2. Pool target `[0xff; 32]` during a Chipnet difficulty-1 window
   (`ch.desired = hard_asic`, block target = `diff_1`): `settle` replaces
   `self.vardiff_target` with `diff_1` first (`channel.rs:596-600`,
   `636-639`), then calls `floor_within(&self.vardiff_target, &easiest,
   POOL_FLOOR_CAP)` (`channel.rs:646`, `1044-1051`, with `POOL_FLOOR_CAP = 96`
   at `channel.rs:52`). `times(&diff_1, 96)` (`channel.rs:1054-1067`) does not
   saturate and pushes `ch.target` to `96 * diff_1`, where
   `share_work(&ch.target)` drops to `0`. With `0x1d00ffff` and `0x1a00ffff`,
   the ratio `expected_hashes(&hard_asic) / expected_hashes(&ch.target)` is
   `1,610,612,736` (about 1.61 billion; the comment in `b870587e` says `6.3M`,
   which corresponds to `0x1b00ffff` rather than `0x1a00ffff`). Prints
   `chipnet_diff1_pool_max: vardiff_ratio=... share_work=0`.
3. Pool target `[0xff; 32]` with a normal hard block (`hard_asic`) and `diff_1`
   desired: caps at `times(&diff_1, POOL_FLOOR_CAP)` with
   `share_work(&ch.target) == 0`.
4. `Channel::retarget` (`channel.rs:665-712`) and `Channel::drop_token_floor`
   (`channel.rs:988-1001`) on a declared channel with `vardiff_window(300, 200)`
   under pool targets `[0; 32]` and `[0xff; 32]`: neither panics, `share_work`
   is `0` under `[0xff; 32]`, and `expected_hashes(&[0xff; 32])` is finite.
5. Pool target 200 times easier than `diff_1` (`times(&diff_1, 200)`) with a
   hard block: caps at `times(&diff_1, POOL_FLOOR_CAP)` (96 times `diff_1`).

### `break_test_217_zero_target_uplink`

File in `b870587e`: `src/stratum_v2/jd/client.rs`. Runs a `CoinbaseOnly`
session against a loopback mock pool twice:

- `open_zero = true`: the pool opens the channel with target `[0; 32]`.
- `open_zero = false`: the pool opens the channel with `[0x44; 32]` and sends
  `SetTarget([0; 32])` after confirming job 1.

Pickaxe accepts `[0; 32]` in both `OpenExtendedMiningChannelSuccess`
(`src/stratum_v2/jd/client.rs:701`) and `SetTarget`
(`src/stratum_v2/jd/client.rs:1180-1184`). The test asserts
`plan.pool_target.get() == [0; 32]`, `summary.state == "active"`, and that a
forwarded share (`nonce = 77`, hash `[0x01; 32]`) does not reach the pool
within 300 ms because `for_pool` rejects it
(`src/stratum_v2/jd/client.rs:1304`, `2482-2484`). Prints `state`,
`last_error`, and `share_forwarded`.

### `break_test_217_rapid_set_target_starves_events`

File in `b870587e`: `src/stratum_v2/jd/client.rs`. Intended to check whether a
700 ms burst of alternating `SetTarget([0x22; 32])` and `SetTarget([0x44; 32])`
frames delays acknowledgement of job 2 by at least 500 ms (printing
`rapid_set_target: job2_ack_ms=...`).

Mock-pool defect: after job 1 is confirmed, the mock sets `flood = true` and
on every loop iteration calls `recv.receive(Duration::from_millis(1))`. While
`flood && Instant::now() < flood_end`, it immediately sends a `SetTarget` frame
and executes `continue`, discarding whatever frame `recv.receive` just read,
including job 2's `SetCustomMiningJob`. Job 2 is therefore never confirmed, and
the test fails in its own mock rather than measuring starvation in Pickaxe.

Reading `src/stratum_v2/jd/client.rs` still shows the structural issue the
test tried to exercise: both `jd_replies.receive(Duration::from_millis(5))`
(`jd/client.rs:873`) and `replies.receive(Duration::from_millis(5))`
(`jd/client.rs:1083`) loop without a per-turn frame cap before reaching
`events.recv_timeout(Duration::from_millis(20))` (`jd/client.rs:1211`).

### `break_test_217_target_transitions_and_before_confirm`

File in `b870587e`: `src/stratum_v2/jd/client.rs`. Uses a `CoinbaseOnly`
session with `easy = [0x44; 32]` and `hard = [0x22; 32]`:

1. Job 1 confirms at `easy` and is recorded in `jobs` as
   `(1, job_id_1, [0x44; 32])` (`src/stratum_v2/jd/client.rs:1123-1124`).
2. The pool sends `SetTarget(hard)`, moving `plan.pool_target` to `[0x22; 32]`.
3. Share 101 (`[0x33; 32]` on job 1) meets job 1's confirmed `easy` target, but
   fails the current `plan.pool_target` check (`jd/client.rs:1304`) and is
   dropped.
4. Job 2 is published and held unconfirmed by the mock pool. Share 102
   (`[0x33; 32]` on job 2) fails the same `plan.pool_target` check
   (`jd/client.rs:1304`) before reaching the `pending` cache
   (`jd/client.rs:1317-1326`), so it is dropped instead of waiting for
   confirmation.
5. The pool sends `SetTarget(easy)` and confirms job 2 at `easy`.
6. Share 103 (`[0x33; 32]` on job 1) meets both current and confirmed `easy`
   and is forwarded; sentinel share 104 (`[0x11; 32]` on job 2) is forwarded.

Asserts `seen == vec![(1, 103), (2, 104)]` and prints
`transitions_and_before_confirm: seen=...`.

### `break_test_217_p2pool_extensions_hostile`

File in `b870587e`: `src/stratum_v2/jd/client.rs`. Sets
`p2pool_prepare_api = Some("http://127.0.0.1:1/jd_prepare")` so
`JdTarget::extensions` (`src/stratum_v2/jd/client.rs:187-193`) requests only
`LARGE_TEMPLATES` (`0x4C54`). Runs 7 cases in both `CoinbaseOnly` and
`FullTemplate` (14 combinations), each with a 3-second deadline asserting
`outcome != "timeout"` and printing `mode`, `case`, `outcome`, and
`(conn_idx, saw_ext)`:

| Case | Mock pool reply to `RequestExtensions` | Pickaxe behaviour (`dev` `3a640498`) |
| --- | --- | --- |
| `RefuseEmpty` | `RequestExtensionsError { unsupported: [0x4C54], required: [] }` | `FullTemplate` stops with `NO_LARGE_TEMPLATES` (`jd/client.rs:599-601`); `CoinbaseOnly` stays active with `payouts = false`, `large = false`. |
| `RefuseUnknownReq` | `RequestExtensionsError { unsupported: [], required: [0x9999] }` | `granted_by` (`jd/client.rs:1567-1575`) errors in both modes because `0x9999` is not implemented. |
| `Silent` | Sleeps 600 ms without answering | `negotiate` (`jd/client.rs:1389-1414`) times out after `negotiation_wait(setup_rtt)` (at least 250 ms, `src/stratum_v2/extensions.rs:505-510`) and returns `Ok(None)`; `FullTemplate` errors (`jd/client.rs:603`), while `CoinbaseOnly` closes the JD connection and reconnects once without asking (`jd/client.rs:604-616`), reaching `active`. |
| `DoubleSuccess` | Two `RequestExtensionsSuccess { supported: [0x4C54] }` frames | First frame is consumed by `negotiate`; the second arrives before the first token and is ignored by `early_extension` (`jd/client.rs:723-726`, `2115-2138`), reaching `active` in both modes. |
| `CloseOnReq` | Closes the JD TCP connection on `RequestExtensions` | `negotiate` maps the receive error to `Ok(None)` (`jd/client.rs:1410`); `FullTemplate` errors, while `CoinbaseOnly` reconnects once without asking and reaches `active`. |
| `UnexpectedMsg` | Answers `RequestExtensions` with `SetupConnectionSuccess` | `granted_by` (`jd/client.rs:1553-1555`) rejects the non-negotiation frame and ends the session in both modes. |
| `GrantWrongExt` | Answers `RequestExtensionsSuccess { supported: [0x5052] }` when only `0x4C54` was requested | `granted_by` intersects `supported` with `requested` (`jd/client.rs:1580-1584`), returning `payouts = false`, `large = false`; `FullTemplate` errors (`NO_LARGE_TEMPLATES`), while `CoinbaseOnly` stays active without enabling `0x5052`. |

## Open points recorded

None of the five points below was changed in PR #217 or PR #219. Points 1, 2,
and 5 were observed by the tests; points 3 and 4 were read in the code and not
proven by a passing test. Points 1 to 3 are fixed in this follow-up while points
4 and 5 remain open.

1. **Zero share target is now refused as malformed**
   (`parse_pool_target` in `src/stratum_v2/jd/client.rs`): `[0; 32]` is rejected
   with `"malformed target"` at channel open and on `SetTarget` instead of
   leaving the uplink `"active"` with no error while dropping every share. Only
   exact zero is refused: a target of 1 is as hopeless and still shows
   `"active"`.
2. **`POOL_FLOOR_CAP` now uses `self.desired`**
   (`Channel::settle` in `src/stratum_v2/channel.rs`): the 96x pool-floor cap
   is taken from `self.desired` rather than the easier block target during a
   Chipnet difficulty-1 window, avoiding pushing `share_work` to `0` against a
   `[0xff; 32]` pool target. In such a window the device holds back shares
   between the block target and an easier pool target, unless 96x
   `self.desired` is easier than the block target.
3. **Reply loops are now bounded per poll**
   (`MAX_REPLIES_PER_POLL = 64` in `src/stratum_v2/jd/client.rs`):
   `jd_replies.receive(5 ms)` and `replies.receive(5 ms)` drain at most 64
   frames per event-loop pass, so every pass ends and handles one local event.
   This guarantees progress, not speed: a pool that sends a frame just under
   every 5 ms on both connections can still stretch a pass to about 640 ms. The
   two 5 ms idle receive waits per outer loop iteration remain unchanged.
4. **Mining connection does not retry without `RequestExtensions` when closed**
   (`src/stratum_v2/jd/client.rs:1434` vs `1407-1411`; code read): `negotiate`
   on the JD connection maps a receive error to `Ok(None)` so `CoinbaseOnly`
   reconnects without asking, whereas `mining_negotiate` propagates the receive
   error with `?` and ends the session.
5. **Shares between old and new targets during target transitions**
   (`src/stratum_v2/jd/client.rs:1304-1326`): checking `plan.pool_target` before
   the job's confirmed target and before the `pending` cache avoids rejections
   after an easier target, at the cost of dropping shares whose hash lies
   between an older easier target and a newly hardened target (both on an
   earlier confirmed job and on an unconfirmed pending job).

## Inspecting or running the tests

Inspect the preserved commit without checking it out:

```sh
git show b870587ee7e50754e60e53bb04d8f1848e203782
```

Before running the tests, scan the commit with the repository supply-chain
guard, then run the five tests on `b870587e`:

```sh
bash .agents/skills/supply-chain-guard/scan.sh . b870587ee7e50754e60e53bb04d8f1848e203782
cargo test --locked --all-features --lib break_test_217_ -- --nocapture
```

On `bce45e47`, four of the five tests pass and
`break_test_217_rapid_set_target_starves_events` fails because of the mock-pool
defect described above.

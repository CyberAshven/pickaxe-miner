# Pickaxe Miner

![Pickaxe Miner](docs/assets/pickaxe-miner-logo.png)

Pickaxe is a Bitcoin Cash mining hub, in the spirit of Gupaxx for Monero: one
program, with a desktop window and a terminal that share the same setup, for:

- **GPU token mining**: the PHOTON and ELECTRIC CashTokens, or both at once with
  a share of the GPUs each. A browser WebGPU miner is also available for PHOTON.
- **BCH ASICs**: a Stratum V1 and V2 server and proxy that your ASICs connect
  to, for solo mining on your own node, a Public Solo Endpoint, a Non-custodial
  Pool or P2Pool v2, and upstream SV2 pools with Job Declaration.
- **Hosting**: a managed P2Pool v2 node, and GPU farms of many rigs under one
  coordinator.
- **Your node**: BCHN or Knuth, on this computer or another, with Fulcrum
  servers as the fallback ([what Pickaxe needs from a node](docs/node-requirements.md)).
- **Updates**: Pickaxe and P2Pool check for, download and verify new releases
  ([updates](docs/updates.md)).

Download it, then double-click **pickaxe-gui** for the window, or run
**pickaxe** in a terminal.

[Download the latest release](https://github.com/CyberAshven/pickaxe-miner/releases/latest)
 · **[Step-by-step guide with screenshots](docs/guide.md)** · [All guides](docs/README.md) · [Container guide](docs/container.md) · [Development and releases](docs/development.md) · [GitLab mirror](https://gitlab.com/CyberAshven/gh-pickaxe-miner)

This README describes the current branch. For a downloaded build, its release
notes describe the features included in that package.

## What to mine

| Asset or mode | Hardware | Networks | Getting started |
| --- | --- | --- | --- |
| PHOTON | Native GPUs; browser WebGPU | Mainnet and Chipnet | Direct token rewards; no funded fee pot. [Quick start](#quick-start-mainnet-tui), [protocol](docs/protocol-profile.md) |
| ELECTRIC | Native GPUs using CUDA or the portable engine | Mainnet and Chipnet | Fund its fee pot using the setup's QR code, then mine. [ELECTRIC guide](docs/electric-token.md) |
| PHOTON + ELECTRIC hash split | Native GPUs | Mainnet and Chipnet | Choose each token's share of the GPUs in one session. [Hash split](docs/hash-split.md) |
| Bitcoin Cash (BCH) | ASICs over Stratum V1 or V2 | Mainnet and Chipnet | Solo mining, upstream pools or managed P2Pool. [ASIC guide](docs/stratum-v2.md), [P2Pool](docs/p2pool.md) |

PHOTON uses its live v3.2 covenant; the retired v0 contract is no longer mined.
ELECTRIC continues to use its existing v1 covenant. The author's ELECTRIC v2 is
a [reference for future tokens](reference/electric-v2/README.md), not a migration
of the current token.

ELECTRIC's fee pot pays the transaction fee and the BCH attached to each token
reward. That attached BCH arrives with the tokens at the reward recipient.
Pickaxe calculates fees from transaction size and the node/server's reported
rate. Setup shows its funding QR, balance and recovery-key location. The
owner-pot dashboard also offers Max/send controls; see the
[pot guide](docs/electric-token.md#signed-fee-pot-claims).

### Upcoming ASIC tokens

SAFA production mining is upcoming. The production ASIC-token registries are
currently empty. The merge-mining
format v2 and Chipnet test hooks are implemented, including tSAFA from an
explicit deployment file; tSAFA is not offered in the normal token selector.
See [BCH merge-mining](docs/merge-mining.md),
[tSAFA on Chipnet](docs/merge-mining.md#tsafa-on-chipnet) and
[ASIC-exclusive token proposals](docs/asic-tokens.md) for their separate status
and remaining deployment checks.

## Chain connections

PHOTON and ELECTRIC can discover state and submit claims through your BCH node
or through Electrum/Fulcrum. A configured node is tried first; the ordinary mode
can fall back to public Fulcrum servers. `--source node` requires the node to
work. Native discovery needs no transaction index and supports a pruned node
that retains the blocks being followed.

The setup also looks at the computer it runs on. With no node saved for the
network, a synced node there that Pickaxe logs in to (BCHN with its cookie) is
used first: GPU tokens take their jobs from it, with the public Fulcrum servers
as the fallback, and ASICs their templates (a Knuth node too; PHOTON needs
`gettxout`, so it keeps Fulcrum there). A Fulcrum server there is tried before
the built-in ones. Nothing is saved, and the BCH node and Fulcrum rows say what
is used; a node still syncing shows its progress and is used from the first
start after it is synced.

BCH solo mining and embedded P2Pool require your own BCH node. When joining a
public pool or public P2Pool with its jobs, the upstream supplies the templates.
Using your own templates at a compatible SV2 pool requires your node and Job
Declaration. Fulcrum supplies indexed token state, not BCH block templates.
See [template sources](docs/stratum-v2.md#template-sources).

## Donations

Pickaxe is free. A small share of mining funds its development:

- **PHOTON and ELECTRIC: 4% of mining work.** 96% of completed candidate
  hashes mine for your wallet; each win pays its recipient directly. The
  donation is work, not a share of guaranteed rewards, so short sessions can
  differ because wins are random.
- **BCH ASIC server: 1%.** One third is mining work and two thirds is each
  block reward (shown as 0.34% and 0.67%, rounded up).

These are also the minimums, in every build. You can raise either in 0.5%
steps under **Advanced settings**, where the donation stays hidden until you
open it: in the setup, open **Advanced**, then Enter (or a click) on the
**Donation ▸** row; while mining, press `a` (or the window's **Advanced
settings** button), then `d` (or the window's **▸ Donation** arrow). The ASIC
server also takes `stratum-v2 serve --donation <percent>`. A change made while
mining, up or down, is saved and needs a restart to apply. Other assets
keep their own donation policies. Actual rewards depend on which work wins.

Pickaxe is free software, and it stays that way: use it, study it, change it
and share it. The donation is what keeps it cared for. If you build your own
version without it, that is your right under the license. We only ask that
your version carries a name of its own, so nobody mistakes it for the Pickaxe
we look after ([NOTICE](NOTICE), term 3).

### For launchers and integrators

A program that starts Pickaxe can take a host fee from the mining it brings:

- `PICKAXE_HOST_ADDRESS` and `PICKAXE_HOST_FEE` (a percent), or
  `--host-address` and `--host-fee`; a flag wins over the environment, and
  both are needed;
- at most 10%, from the miner's share, never from the donation;
- solo PHOTON pays it as work and BCH solo on the ASIC server as a coinbase
  output; ELECTRIC and other modes do not use it;
- set at each start and never saved; shown in Advanced settings.

A website can host the browser miner with one tag and take the same host fee
from its visitors' PHOTON mining:

```html
<script type="module" src="/pickaxe/element.js"></script>
<pickaxe-miner host-address="bitcoincash:q..." host-fee="2"></pickaxe-miner>
```

See [docs/embedding.md](docs/embedding.md) and [docs/fee-policy.md](docs/fee-policy.md).

## ASICs and pools

The ASIC server's workers page shows each device's own report, and Enter opens
the highlighted row's Device panel, online or offline, with confirmed controls
(restart, pause, resume, blink its light to find it, Avalon work levels) for
most makes, through [asic-rs](https://github.com/256foundation/asic-rs).
With `--upstream`, it sends your devices to a remote Stratum V2 pool instead of
your own node: SV1 firmware through `--sv1-listen`, and SV2-native firmware
through the optional SV2 door (`--listen`), both with backup pools in order;
there the pool builds the blocks, so the donation is that share of mining work
at the pool. See [docs/stratum-v2.md](docs/stratum-v2.md).

### For pool operators

Run a pool lets others mine BCH through your server, in one of three modes;
none holds anyone's money, as each block's coinbase pays directly:

- **Public Solo Endpoint** (`stratum-v2 serve --public --pool-fee 2
  --pool-fee-address <address>`): others mine Solo through your server; each
  miner keeps their own blocks. Your fee comes from the coinbase, mining work,
  or both, to any address, a multisig included.
- **Non-custodial Pool** (`--own-p2pool --public --p2pool-standalone`): people
  on your server share every block by their work; P2Pool runs inside, on your
  server alone.
- **P2Pool v2** (`--own-p2pool --public`): the same, linked with other P2Pool
  servers.

See [docs/pool.md](docs/pool.md).
Run a pool, **GPU rigs**, is a Public Solo Endpoint for GPU rigs: each rig mines
for its own address and your fee is a share of mining time. Press `i` on the dashboard for Connection
info: the addresses (and, for rigs, the command) miners copy, for your network
and, with [Tailscale](https://tailscale.com), from anywhere.

## How to start

Double-click `pickaxe-gui` for the window or run `pickaxe` in a terminal: both open the same setup. Or use the command line. A [step-by-step guide with screenshots](docs/guide.md) walks through each.

| To | In the setup (`pickaxe`) | On the command line | Guide |
|---|---|---|---|
| Mine PHOTON on your GPUs | GPU mining | `pickaxe mine --address <yours>` | [Quick start](#quick-start-mainnet-tui) |
| Mine ELECTRIC on your GPUs | GPU mining, ELECTRIC; fund its fee pot | `pickaxe electric mine --address <yours>` | [docs/electric-token.md](docs/electric-token.md) |
| Split your GPUs between both tokens | GPU mining, Hash split | `pickaxe split --share photon=80 --share electric=20 --address <yours>` | [docs/hash-split.md](docs/hash-split.md) |
| Mine GPU tokens from a desktop window | – | `pickaxe-gui`, or a double-click on it (release) or `pickaxe gui` (source build with `--features gui`) | [docs/desktop-window.md](docs/desktop-window.md) |
| Mine with GPUs on many machines | GPU mining; rigs: Join a GPU pool or farm | coordinator `--rigs-listen 0.0.0.0:3340`, rigs `--coordinator HOST:3340 --coordinator-key KEY` | [docs/farm.md](docs/farm.md) |
| Join someone's GPU pool | GPU mining, Join a GPU pool or farm | `pickaxe mine --coordinator HOST:3340 --coordinator-key KEY --address <yours>` | [docs/farm.md](docs/farm.md) |
| Mine on HiveOS, mmpOS or RaveOS | – | the release's custom-miner package for your system | [docs/farm-os.md](docs/farm-os.md) |
| Let other people's GPU rigs mine through your computer | Run a pool, GPU rigs (a Public Solo Endpoint for GPU rigs) | `pickaxe mine --rigs-listen 0.0.0.0:3340 --rigs-only --rigs-public --rigs-fee 2 --address <yours>` | [docs/pool.md](docs/pool.md#a-public-solo-endpoint-for-gpu-rigs) |
| Mine BCH solo with your ASICs | ASIC mining, Solo | `pickaxe stratum-v2 serve` (your BCH node) | [docs/stratum-v2.md](docs/stratum-v2.md) |
| Point your ASICs at a pool | ASIC mining, Join a pool | `pickaxe stratum-v2 serve --sv1-listen 0.0.0.0:3333 --listen 0.0.0.0:3344 --upstream stratum2+tcp://HOST:PORT/KEY` | [docs/stratum-v2.md](docs/stratum-v2.md) |
| Mine your ASICs at your own P2Pool v2 node | ASIC mining, Join a pool, P2Pool; Your templates: your node's | `pickaxe stratum-v2 serve --own-p2pool` | [docs/p2pool.md](docs/p2pool.md) |
| Let others mine Solo through your server | Run a pool, ASIC, Public Solo Endpoint | `pickaxe stratum-v2 serve --public --pool-fee 2 --pool-tag /MyPool/` | [docs/pool.md](docs/pool.md) |
| Run a Non-custodial Pool or P2Pool v2 | Run a pool, ASIC, Non-custodial Pool or P2Pool v2 | `pickaxe stratum-v2 serve --own-p2pool --public [--p2pool-standalone] --pool-fee 1` | [docs/pool.md](docs/pool.md#a-non-custodial-pool-or-p2pool-v2) |
| Mine at a pool with your own node's templates | ASIC mining, Join a pool; Advanced: Job Declaration | `pickaxe stratum-v2 serve --sv1-listen 0.0.0.0:3333 --upstream stratum2+tcp://HOST:PORT/KEY --job-declaration` | [docs/job-declaration.md](docs/job-declaration.md) |
| Serve your node's templates to SV2 pools and P2Pool | ASIC mining, Solo; Advanced: Serve templates | `pickaxe stratum-v2 serve --tp-listen 0.0.0.0:8442` | [docs/stratum-v2.md](docs/stratum-v2.md#serving-templates-to-a-pool-template-distribution) |

A server or coordinator shows where devices and rigs connect on its
dashboard (`i` or `I`, Connection info), ready to copy, for your network and,
with [Tailscale](https://tailscale.com), from anywhere. Choose your node or pool
connection for BCH, and your node or Fulcrum connection for GPU tokens, as
described under [Chain connections](#chain-connections).

## Supported platforms

Releases are built for Windows (x86_64 and ARM64), Linux (x86_64 and ARM64, also as `.deb` packages for Debian and Ubuntu) and Apple Silicon macOS, each with the desktop window (`pickaxe-gui`) beside the terminal program (`pickaxe`). There is also a browser miner (WebAssembly on browser WebGPU), packages for HiveOS, mmpOS and RaveOS, and a headless Linux x86_64 Docker image ([container guide](docs/container.md)).

The ARM64 builds (for example Raspberry Pi 5, Ampere servers and Snapdragon laptops) mine through the portable engine (Vulkan, or DirectX 12 on Windows).

| GPU | Engine |
| --- | --- |
| NVIDIA GeForce RTX 50 series (`sm_120`) | CUDA |
| AMD Radeon RX 6000, 7000 and 9000 (`gfx1030`-`gfx1034`, `gfx1100`-`gfx1102`, `gfx1200`-`gfx1201`) | Native HIP T2 |
| AMD integrated (Ryzen) and other AMD GPUs | Portable engine on Vulkan |
| Intel GPUs | Portable engine on Vulkan, or on DirectX 12 when the Vulkan driver fails |
| Other NVIDIA GPUs | Portable engine on Vulkan, chosen automatically (the CUDA kernels target `sm_120` only) |
| Apple Silicon (M1 and later) | Portable engine on Metal |
| GPUs no other engine finds: older integrated GPUs without Vulkan or DirectX 12, ARM GPUs (Mali, Adreno) with only an OpenCL driver | OpenCL engine, used only when no other engine finds a GPU, or with `--backend opencl` |
| Browser miner: browsers with WebGPU enabled (Chrome, Edge, Firefox, Safari on supported systems) | PHOTON on the portable engine in WebAssembly |

PHOTON supports the engines above. ELECTRIC currently supports CUDA and the
portable engine; use `--backend wgpu` on systems without CUDA.

The engine is selected automatically, and one miner mines on every discrete GPU of the machine, each on its best engine ([several GPUs](#several-gpus)). An integrated GPU mines automatically only when no discrete GPU is present. `devices` lists every GPU with its engine. HIP runs C++ kernels by default; `PICKAXE_HIP_KERNELS=rust` selects the kernels built from the shared Rust engine. Which kernels each GPU runs, how they are built and how to switch: [GPU code map](docs/gpu-sources.md). All documentation: [docs](docs/README.md).

## Quick start: mainnet TUI

From the extracted download folder, run the command for your platform:

| Platform | Command |
| --- | --- |
| Windows PowerShell | `.\pickaxe.exe` |
| Linux | `./pickaxe` |
| Apple Silicon Mac | `./pickaxe` |

Double-clicking the executable opens the same setup. The interactive setup opens with Mainnet selected. Enter your payout address
and choose **Start mining**. Saved profiles keep your settings for next time.
To start PHOTON directly in the mining TUI, use
`pickaxe mine --address "YOUR_MAINNET_PAYOUT_ADDRESS"`, replacing the placeholder
with your valid payout CashAddr. Choose ELECTRIC, Hash split
or ASIC mining in setup for the other modes. Servers are selected automatically
for GPU tokens; BCH setup asks for the node or pool its mode needs.

PHOTON, ELECTRIC and hash-split sessions share a dashboard with per-token rates,
wins and work, plus shared GPU utilization, temperature and power. Select a
token for its own details. `G` shows charts (hidden initially), `A` opens
Advanced settings, `F` opens ELECTRIC's pot details, and `B` safely returns to
profiles after pending claims or sends are settled. See
[dashboard controls](docs/hash-split.md#the-shared-mining-dashboard).

### Portable engine in the TUI

The portable engine mines on any GPU above that has no native engine:

| Where | Command |
| --- | --- |
| Windows | `.\pickaxe.exe mine --network mainnet --backend wgpu` |
| Linux | `./pickaxe mine --network mainnet --backend wgpu` |
| Windows on DirectX 12 | Put Microsoft's `dxcompiler.dll` and `dxil.dll` next to `pickaxe.exe` ([details](docs/portable.md#directx-12-on-windows-optional)), run `$env:PICKAXE_WGPU_API = 'dx12'`, then the Windows command |

Automatic selection already picks the portable engine for every GPU without a native engine; `--backend wgpu` forces it.

### Several GPUs

One miner drives all of a machine's GPUs: they mine the same job for your address with separate work, so they never compete for the same reward. By default every discrete GPU mines:

| Mine on | Add to the mine command |
| --- | --- |
| Every discrete GPU | nothing (default) |
| Every GPU, integrated included | `--include-integrated` |
| Chosen GPUs | `--device 0,2`, with the numbers `devices` prints |

In setup, Enter on the GPU row lists the GPUs with a checkbox each, and a profile remembers the choice. The dashboard shows each GPU's rate and temperature. A GPU that fails restarts by itself while the others keep mining.

### Several machines

Your other machines can mine as rigs of one coordinator, so they never compete for the same reward either. The coordinator is your normal miner with one more option: only it talks to the chain and claims, and every rig signs with its own key. The link is encrypted, and a rig trusts only the coordinator whose key it was given.

| Machine | Command |
| --- | --- |
| The coordinator | your usual `mine` command plus `--rigs-listen 0.0.0.0:3340`; add `--rigs-only` for a coordinator that uses no GPU, on any computer |
| Each rig | `pickaxe mine --coordinator <coordinator address>:3340 --coordinator-key <key>`, optionally `--rig-name <name>` |

The coordinator prints its key when it starts and shows it on the dashboard with the rigs connected, their GPUs, rate and winners. Rigs need no address, server or node of their own and report their status as text lines; without the coordinator they pause. Repeat `--coordinator` and `--coordinator-key` (in the same order) to give a rig backup coordinators, tried in order. Press `I` on the coordinator's dashboard for the exact command each rig runs, for your network and, with Tailscale, from anywhere. For farms (rigs as services, ports, rigs in other places, the live test) see [docs/farm.md](docs/farm.md); with `--rigs-public` a coordinator runs a public GPU pool, where each rig mines for its own `--address` and the operator's fee is a share of mining time.

### Browser miner

The PHOTON browser miner uses the portable engine compiled to WebAssembly.
Choose a browser with WebGPU enabled on your system. In the extracted browser
download, run this command (Python required), then open `http://127.0.0.1:8080`,
choose Mainnet or Chipnet, enter your payout address and press **Start mining**:

```sh
python -m http.server 8080 --bind 127.0.0.1 --directory web
```

Browser intensity defaults to 50% and changes in Advanced apply after the
current batch. Pause native GPU mining before using the browser miner. Keep
the tab open while mining. Names: `wgpu` is the Rust GPU library inside Pickaxe
(the `--backend wgpu` option), and WebGPU is the browser API
([names](docs/gpu-sources.md#names), [portable builds](docs/portable.md)).

## Install

Download the archive for your operating system and architecture from the
[latest release](https://github.com/CyberAshven/pickaxe-miner/releases/latest).
Use the release's `SHA256SUMS.txt` to verify the download, then extract the
archive and open a terminal in its extracted folder. Keep the executable and
its bundled GPU files together.

Linux:

```bash
./pickaxe
```

Debian or Ubuntu (amd64 / arm64):

```bash
sudo apt install ./pickaxe-miner_VERSION_ARCH.deb
pickaxe
```

See [release package notes](docs/packages.md) for architecture and glibc requirements.

Windows PowerShell:

```powershell
.\pickaxe.exe
```

Headless, from the same directory:

```bash
./pickaxe mine --no-tui
```

```powershell
.\pickaxe.exe mine --no-tui
```

## Setup and profiles

Without `--no-tui`, the miner opens a short setup:

1. **Profiles**: your saved profiles. Enter on one opens its settings with Start selected, so a second Enter mines. `R` renames and `D` deletes (with a confirmation).
2. **What to do**: GPU mining, ASIC mining, or run a pool for other miners.
3. **Network**: Mainnet or Chipnet.
4. **Token**: the GPU tokens for that network (with ELECTRIC and a Hash split between them, [docs/hash-split.md](docs/hash-split.md)), or for ASIC, "BCH + merge-mined CashTokens" or "ASIC-exclusive CashTokens (SAFA, ...)". Choosing BCH starts the BCH ASIC server, which builds blocks from your own BCH node (see [docs/stratum-v2.md](docs/stratum-v2.md)); the BCH node list finds Bitcoin Cash Node on the same computer, which needs no password. ASIC-exclusive tokens come later.
5. **Settings + Start**: GPU, payout address, intensity, Fulcrum servers, BCH node and profile name on one page. GPU mining adds a Token row to change the token and a Mining row: solo, or join a GPU pool or farm with its coordinator's address and key (its Connection info shows them), as a rig; a farm's rigs can run HiveOS, mmpOS, RaveOS, SimpleMining OS and the like. ASIC mining adds a Mining row: **Solo** (your blocks pay you, from your node), or **Join a pool**: a normal SV2 pool's address and key, or P2Pool, either a P2Pool node to join or your own **P2Pool v2** node that Pickaxe runs with your BCH node ([docs/p2pool.md](docs/p2pool.md)). With ELECTRIC chosen, alone or in a hash split, the settings show its fee pot with a QR code to fund it and its balance as it comes in. Running a pool asks for the miners' hardware: **ASIC** asks for its mode (**Public Solo Endpoint**, **Non-custodial Pool** or **P2Pool v2**), your node, the fee and its address (a Public Solo Endpoint also where the fee comes from; the P2Pool modes P2Pool's own donation, fallback pools and, for P2Pool v2, your peers), then starts that server; **GPU rigs** (a Public Solo Endpoint for GPU rigs) asks for the token's servers, the fee (a share of each rig's mining time) and its address, then coordinates the pool's rigs ([docs/pool.md](docs/pool.md)). The Pool row of Join a pool takes the pool's address or its one-line `stratum2+tcp://HOST:PORT/KEY`, which fills the key; its Advanced section also has an **SV2 door** (off by default), which lets SV2-native devices connect to this computer and mine at that pool, while the SV1 port's devices keep connecting as usual.

Fulcrum servers and nodes you add are saved once per network in `config.sources.json`, next to `config.profiles.json`, and shared by every profile on that network. Servers you add that are not built in are tried first; built-in servers, including ones you also saved, are ranked by health. Servers and nodes saved inside older profiles move there automatically. Press `S` while mining to change the address or intensity, or to use another server for the session; `A` opens Advanced settings.

## Mainnet and Chipnet

Choose the network in setup or pass `--network mainnet` or `--network chipnet`.
Mainnet is the default. Saved sources are separate for each network.

From an extracted native package, PHOTON test mining starts with:

```bash
./pickaxe --network chipnet mine --address 'bchtest:YOUR_TOKEN_AWARE_P2PKH_ADDRESS'
```

For ELECTRIC, use the same network selection with `electric mine`, and fund
the Chipnet pot shown by setup. BCH ASIC mining also uses the network selected
in setup; its node or upstream pool must serve that network. See the
[ELECTRIC](docs/electric-token.md#chipnet) and [ASIC](docs/stratum-v2.md) guides.

Replace the placeholder with your valid payout CashAddr. Mainnet requires
`bitcoincash:` and Chipnet requires `bchtest:`; mismatched addresses are rejected,
never converted. Chipnet and other BCH test networks share the address prefix,
so the prefix alone cannot distinguish those networks.

## Diagnostic logging

Optional file logging is disabled by default. Set `PICKAXE_TUI_LOG` before starting the interactive TUI to append timestamped events and status snapshots (about every 10 seconds) to a local file. Choose a writable location; its parent directory must already exist. This option does not apply to `--no-tui` mode.

Windows PowerShell, from the extracted release directory:

```powershell
$env:PICKAXE_TUI_LOG = "$PWD\pickaxe-diagnostic.log"
.\pickaxe.exe mine
```

To disable logging for the next launch in that PowerShell session:

```powershell
Remove-Item Env:PICKAXE_TUI_LOG -ErrorAction SilentlyContinue
.\pickaxe.exe mine
```

Linux, from the extracted release directory:

```bash
PICKAXE_TUI_LOG="$PWD/pickaxe-diagnostic.log" ./pickaxe mine
```

That Linux command enables logging for that invocation only. If the variable was exported in your shell, remove it before the next launch:

```bash
unset PICKAXE_TUI_LOG
./pickaxe mine
```

Stop the existing miner before relaunching. Changing the variable in a shell does not change a running miner, and a launcher script that sets it will enable logging again. There is no live logging toggle; `/logs` only displays runtime events in the TUI.

Log files are appended to without automatic rotation or a size limit. After an investigation, stop the miner before archiving or deleting the log, and disable logging for subsequent runs.

## Build

Rust is the default CUDA mining backend. Build its GPU kernels with the pinned
nightly compiler, then build the executable with stable Rust.

Linux:

```bash
rustup toolchain install nightly-2026-04-02 --profile minimal --component rust-src,llvm-tools-preview,llvm-bitcode-linker
bash tools/build-rust-kernels.sh sm_120
cargo build --release --locked
```

Windows PowerShell 7:

```powershell
rustup toolchain install nightly-2026-04-02 --profile minimal --component rust-src,llvm-tools-preview,llvm-bitcode-linker
./tools/build-rust-kernels.ps1 -Architecture sm_120
cargo build --release --locked
```

The legacy CUDA C++ backend remains available with
`cargo build --release --locked --no-default-features --features tail-grind`.
Use a separate output directory when comparing the two builds.

The source-build binary is `target/release/pickaxe_miner` (`pickaxe_miner.exe`
on Windows); release archives name it `pickaxe` or `pickaxe.exe`. Run
`--version` to see the version of your build. Keep the supplied `cuda/build`
directory beside the executable. Release archives include the required GPU files.

The release CUDA files target NVIDIA `sm_120`. AMD HIP retains its existing backend. Other NVIDIA architectures require compatible CUDA files and separate validation.

Interactive TUI:

```bash
cargo run --release -- mine
```

Headless:

```bash
cargo run --release -- mine --no-tui
```

List GPUs:

```bash
cargo run --release -- devices
```

Benchmark:

```bash
cargo run --release -- benchmark
```
## Limitations

- GPU token mining needs a GPU; there is no CPU mining fallback. An ASIC server or rigs-only coordinator can run on a host without a mining GPU.
- CUDA performance was measured on the local NVIDIA GPU; HIP artifacts are build-verified, without a physical AMD performance claim.

## Features

- High-performance native GPU mining
- Every GPU of a machine in one miner, with per-GPU status
- PHOTON and ELECTRIC GPU mining on Mainnet and Chipnet
- Hash split between GPU tokens in one session
- ELECTRIC funding QR, signed fee-pot claims and owner-controlled recovery
- BCH ASIC mining over SV1/SV2, managed P2Pool and pool Job Declaration
- Automatic winner verification and submission
- Runtime intensity control from 10% to 100%
- Safe live payout-address switching
- Fulcrum/Electrum connectivity
- Native BCH node validation and transaction broadcast
- Interactive Ratatui interface
- Desktop window for GPU mining (separate GUI-enabled release executable)
- Debian packages for amd64 and arm64, alongside portable archives
- Headless x86_64 GPU runtime container on GitHub Container Registry
- Headless and JSON operation
- Persistent, bounded GPU memory architecture
- Stale-job and generation protection
- Device discovery and benchmark tools

The `reference/` directory contains PHOTON and ELECTRIC material used for
implementation and correctness testing, including future-contract references.
Its `shared-t2/` and `shared-stages/` folders hold the portable engine's WGSL,
generated from `rust-engine/` by `tools/shared-gpu-proof/sync_filter.py` and never
edited by hand.

## Development

`dev` is the alpha/testing branch; `master` is stable. Changes move through reviewed PRs. See [development and release steps](docs/development.md) and [Rust security checks](docs/rust-security.md).

## License

Pickaxe Miner is licensed under the [GNU Affero General Public License, version 3.0 only](LICENSE) (`AGPL-3.0-only`), with the additional terms in [NOTICE](NOTICE) under section 7 of that license: anyone who conveys Pickaxe or a work based on it, or runs a modified version for users over a network, keeps the attribution "Pickaxe Miner by CyberAshven" with a link to https://github.com/CyberAshven/pickaxe-miner in the program's notices (`--help`, the terminal Help screen, the window's Updates panel) and in the documentation of any product that ships it; a modified version is marked as changed and does not present itself as the official Pickaxe Miner. A version that removes the donation or sets it below the minimum uses a name of its own, not Pickaxe. Third-party components and reference materials retain their respective licenses.

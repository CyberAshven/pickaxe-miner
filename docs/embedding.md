# Embedding the browser miner

A site can put Pickaxe's browser miner on its own page with one tag or one
call, and take a host fee from the mining it brings. Mining runs in the same
Rust WebAssembly engine as the Pickaxe page (`src/browser.rs`) on the
visitor's GPU through WebGPU. The visitor gives only a payout address: no
wallet, no private key, no account.

## 1. Serve the bundle

Download `pickaxe-miner-<version>-browser.tar.gz` from a
[release](https://github.com/CyberAshven/pickaxe-miner/releases) and check
it against that release's `SHA256SUMS.txt`. Serve its `web/` directory as
static files, for example under `/pickaxe/`. Do not bundle or rename the
files: each module finds the WASM and the GPU table beside itself. Pin the
version. A newer engine arrives only when you replace these files.

`photon-generator-table.bin` (64 MiB) is optional. Without it the engine
builds the same table in a worker the first time a visitor starts (about 15 s
of CPU) and the browser keeps it in Cache Storage for later starts. Either
way the engine checks its SHA-256 before any GPU work. Leave it out on a host
with file size limits, such as GitHub Pages.

The page needs HTTPS (or localhost) and a Content-Security-Policy that
allows WebAssembly and the Fulcrum servers:

```
script-src 'self' 'wasm-unsafe-eval'; connect-src 'self' wss:
```

## 2a. One tag

```html
<script type="module" src="/pickaxe/element.js"></script>
<pickaxe-miner token="photon" host-address="bitcoincash:q..." host-fee="2"></pickaxe-miner>
```

The tag shows the payout address field, the work split (for example
"Work: donation 4%, host 2%, miner 94%."), intensity, Start, Stop,
status and hashrate. It uses plain elements with no styles of its own, so the
site's CSS applies; the form has the class `pickaxe-miner`, and the split,
status and hashrate lines have `pickaxe-split`, `pickaxe-status` and
`pickaxe-stats`.

| Attribute | Meaning |
| --- | --- |
| `network` | `mainnet` (default) or `chipnet` |
| `token` | CashToken to mine (for example `photon`); omit for the engine default |
| `host-address` | the site's payout address |
| `host-fee` | percent of the work, at most 10 |
| `donation` | raise the donation; it cannot go lower than the token's |
| `address` | prefill the visitor's address |
| `intensity` | starting intensity, 10 to 100 (default 50) |

The tag sends `pickaxe-status`, `pickaxe-log` and `pickaxe-stats` events
with the text in `event.detail`, for a site that wants its own display.

## 2b. One call

A site with its own controls (a Svelte or React page, say) loads the module
at run time and calls `mine`:

```js
const { mine, workSplit } = await import('/pickaxe/embed.js');

// Show this line before the visitor starts.
splitLine.textContent = await workSplit('mainnet', 2, 0, 'photon');

const mining = mine({
  token: 'photon',
  address: visitorAddress,
  host: { address: 'bitcoincash:q...', percent: 2 },
  onStatus: text => { statusLine.textContent = text; },
  onStats: text => { statsBox.textContent = text; },
});
stopButton.onclick = () => mining.stop();
await mining.done; // settles on stop, rejects with the reason mining ended
```

`mine` options: `address` (required), `network`, `token`, `host`,
`donationPercent`, `intensity`, `endpoints` (Fulcrum `wss://` servers; the
default is the list compiled into the engine), `onStatus`, `onLog`, `onStats`,
`onProgress`, `onAddress` and `storage`. Lock your embed to a specific `token`
(such as `'photon'`) so adding more CashTokens to the shared Pickaxe engine
later does not expose other tokens on your page. `onStats` gives the Pickaxe
page's two text lines; `onProgress` gives the same figures as numbers once per
second: `{ hashrate, averageHashrate, accepted, elapsedMs }`, rates in hashes
per second. `mining.setIntensity(percent)` changes intensity while mining.
`config(network)` returns the engine's version, tokens, servers and script
hash.

## The host fee

- At most 10% of the work, taken from the visitor's share after the
  donation. The donation is compiled into the WebAssembly; a host may raise
  it, never lower it.
- It is paid on-chain: the host is one of the work recipients, and a reward
  found during the host's share pays the host's address directly.
- Address and percent go together; the engine checks the address for the
  network and refuses a fee over 10% before any GPU work.
- Show the work split before the visitor starts. The tag does this itself.
- The fee holds on your page only. Anyone can serve the same files without it.

## Limits

- Only PHOTON runs in the browser engine today; ELECTRIC and the hash split are
  desktop features for now. Setting `token` locks your site to one token as
  more CashTokens are added to the browser engine later.
- WebGPU, WebAssembly and Web Locks must be available; `done` rejects with
  the reason when they are not. One tab per site mines at a time.
- The visitor's address and any pending reward are kept in `localStorage`,
  so a reward found just before a reload is still sent. A page that cannot
  use `localStorage` (a sandboxed frame) must pass `storage`.
- The files are AGPL-3.0. Keep the bundle's `LICENSE` with them and link to
  the source.

More on the browser miner (the bundle, the work schedule, intensity and
server refresh) is in [portable.md](portable.md#browser-miner).

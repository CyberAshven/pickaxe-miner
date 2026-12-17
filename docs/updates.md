# Pickaxe updates

Pickaxe updates itself from its GitHub releases, as Gupaxx does in its
window and Claude Code does in the terminal: a quiet check, a one-line
notice, a download in the background, "restart to apply". P2Pool v2's own
updates are in the same place in the window.

## The trust rule

The GitHub account that publishes Pickaxe was used to push malicious code
in 2026, so an unverified GitHub release proves nothing: anyone holding the
account could upload a tampered binary. Pickaxe verifies a release's checksum
file (`SHA256SUMS.txt`) before trusting it:

- **Offline minisign keys (`TRUSTED_KEYS` in `src/update/trust.rs`):** when
  one or more offline public keys are compiled in, Pickaxe requires a valid
  [minisign](https://jedisct1.github.io/minisign/) signature
  (`SHA256SUMS.txt.minisig`) from one of those keys and never downgrades to
  keyless Sigstore. The owner keeps the secret key offline; it is never in
  the repository, on a build machine or in CI.
- **Keyless Sigstore/Cosign (`PICKAXE_SIGSTORE` in `src/update/trust.rs`):**
  when `TRUSTED_KEYS` is empty, Pickaxe verifies the Cosign bundle
  (`SHA256SUMS.txt.sigstore.json`) published by `.github/workflows/release.yml`
  offline against Sigstore's embedded production trusted root (Fulcio
  certificate chain, CT SCT and Rekor transparency log inclusion proof). It
  enforces the OIDC issuer (`https://token.actions.githubusercontent.com`),
  workflow SAN (`CyberAshven/pickaxe-miner/.github/workflows/release.yml` at
  `refs/heads/master` or `refs/tags/<tag>`), immutable repository ID
  (`1378762437`), owner ID (`130158492`) and `github-hosted` runner claims.

Keyless CI signing proves a release came from a `github-hosted` run of
`release.yml` rather than an upload with a stolen token alone, and lets
Auto-update run by default so users (and host launchers such as BCHN Dirty)
receive verified updates automatically. An offline minisign key kept off
GitHub goes further and prevents even a compromised GitHub account or
workflow change from signing a release.

| Release | What Pickaxe does |
|---|---|
| Verified by a compiled-in offline minisign key, or (when `TRUSTED_KEYS` is empty) by Sigstore/Cosign for `release.yml`, and the archive matches the checksum | Installs it by itself when Auto-update is on |
| Missing signature/bundle, untrusted workflow/identity, unknown key or invalid signature | Shows it, never installs it by itself. U, the Update button or `pickaxe update` say **Unsigned release** and why, then ask before installing |

In every case:

- The archive's SHA-256 must match the line for it in `SHA256SUMS.txt`
  and GitHub's own record of the asset (its `digest`), when GitHub gives one.
  The archive name carries the version, so a signed checksum file from an
  older release cannot be passed off as a newer one.
- Downloads use https only, from `api.github.com` and `github.com`, and
  follow redirects only to GitHub's release file hosts
  (`release-assets.githubusercontent.com`, `objects.githubusercontent.com`).
- The archive may be no larger than the size GitHub lists for it, and never
  more than 512 MiB. The release description may be at most 1 MiB, the
  checksum file 64 KiB, the minisign signature 4 KiB and the Sigstore bundle
  64 KiB.
- Nothing is unpacked before the SHA-256 matches. Nothing from the archive
  runs before the next start, and only after it is in place.
- Only minisign's default signatures (pre-hashed, `ED`) are accepted. Legacy
  signatures (`minisign -l`) are refused. Only detached blob `MessageSignature`
  bundles are accepted for `SHA256SUMS.txt.sigstore.json`.

This build ships with `PICKAXE_SIGSTORE` enabled and `TRUSTED_KEYS` empty, so
releases signed by `.github/workflows/release.yml` auto-update by default.

## What you see

**Terminal.** One line on the right of the top border of the setup and the
GPU dashboards, only when there is news:

- `Pickaxe v0.0.5 available · U to update`
- `Pickaxe v0.0.5 available · Unsigned release: update manually (U)`. U
  says why it is unsigned and asks. U again installs it, X keeps the version
  you have.
- `Updating… 42%`
- `Updated to v0.0.5 · restart to apply`

X hides the notice until there is other news. While mining, U only
downloads: Pickaxe never restarts a session by itself. On the profiles
screen, where no session runs, U restarts into the installed version. The
**Pickaxe updates** row at the end of every profile's Advanced section
switches between on, notify and off. It is saved for the whole app, not for
the profile.

**Window.** Every top bar has an **Updates** button, with a dot while there
is news. Its panel shows this version, the newest one with its release
notes, whether it is signed, **Update** (an unsigned release asks first and
says why), progress, **Restart Pickaxe** (only between sessions) and the
Auto-update and checks boxes. Below that is **P2Pool v2**: the installed and
newest versions, whether the release is signed, **Update P2Pool**,
**Roll back** and P2Pool's own auto-update. This section uses P2Pool's
existing updater ([p2pool.md](p2pool.md)).

## When it checks

Pickaxe checks once at start and then every 6 hours, with one request to
`releases/latest` that carries the last answer's ETag. An unchanged answer
is a 304 and costs nothing against GitHub's rate limit. A start within 15
minutes of the last check reuses that check. A newer release also needs its
checksum file and signature or Sigstore bundle, which are downloaded once and
kept. Nothing else polls.

`--no-update-check` turns checks, installs and the swap off for one run.
`pickaxe update set --check off` turns checks off for good.

## Started by a node

When the P2Pool service runs on its own for a node, it checks for a newer Pickaxe every 10 minutes instead of every 6 hours. It verifies a new Pickaxe the same way the window does, and installs it only when that check passes. After the install it exits with code 75, so the node restarts it onto the new version at once.

## Through a proxy

With `PICKAXE_PROXY=socks5h://HOST:PORT` (or `socks5://HOST:PORT`) set,
the web requests Pickaxe makes to another computer go through that SOCKS5
proxy: update checks and downloads, P2Pool releases, and the API of a P2Pool
node on another computer. With `socks5h` the
proxy looks up the names, as Tor needs, so no name lookup leaves this
computer; with `socks5` this computer looks them up. Requests to this
computer, such as a local node API, stay direct. A value that is not one of
these, or a proxy that does not answer, stops the request: Pickaxe never
falls back to a direct connection. A node that runs behind a proxy, such as
BCHN Dirty with `-proxy`, passes it when its MINE button starts Pickaxe.
The proxy takes no login. Connections to nodes, Fulcrum servers, pools and
P2Pool peers do not use it.

## Installing and applying

An update is downloaded and checked, then unpacked into
`updates/versions/<tag>/` beside the configuration (on Windows
`%APPDATA%\Pickaxe\updates\`) and recorded in `updates/installed.json` as
pending. At the next start of `pickaxe mine` or `pickaxe gui`, or when you
press restart between sessions, the pending version takes the program's
place:

1. What runs now is kept in `versions/` to roll back to. For the first
   update from a version you installed by hand, its files are copied there
   first.
2. Each file and folder of the new package (`pickaxe.exe`, `cuda/`,
   `hip/`, `README.md`, the licenses) in the program's folder is renamed
   aside into `.pickaxe-old-<time>/`. Windows lets a running program be
   renamed, but not overwritten. Then the new one is copied in. If any step
   fails, the old files are put back.
3. The new program starts with the same command line. On Windows, the old
   process waits for it in the terminal. The files set aside are removed at
   a later start, once nothing runs from them.

The swap waits, and says why, when another Pickaxe is running or a claim is
pending: an ELECTRIC pot journal (`*.pending.json`) holding a claim, or a
coordinator's `*.rig-winners.json` holding unclaimed winners. It also waits
when the program is not a release package's `pickaxe(.exe)` or
`pickaxe-gui(.exe)`, such as a development build.

## Commands

```
pickaxe update                      check now and install a newer release
pickaxe update --check              only say whether one is out
pickaxe update --yes                install an unsigned release without asking
pickaxe update status               running, installed, previous, last check, settings
pickaxe update rollback             the previous version starts next time
pickaxe update set --auto-update on|off
pickaxe update set --check on|off
```

Auto-update is on by default when the build has a trust policy (keyless
Sigstore workflow or offline minisign key). Otherwise it is notify: Pickaxe
tells you, and you install.

## Verifying releases from downstream projects

Downstream projects and users can verify any Pickaxe release directly with
Cosign and GitHub CLI before trusting its checksums:

```sh
cosign verify-blob SHA256SUMS.txt \
  --bundle SHA256SUMS.txt.sigstore.json \
  --certificate-oidc-issuer "https://token.actions.githubusercontent.com" \
  --certificate-identity-regexp "^https://github\.com/CyberAshven/pickaxe-miner/\.github/workflows/release\.yml@(refs/heads/master|refs/tags/pickaxe-miner-v.*)$"
sha256sum -c SHA256SUMS.txt --ignore-missing
gh attestation verify <archive> --repo CyberAshven/pickaxe-miner
```

## For the owner: offline minisign signing

All of this happens on an offline computer that holds the secret key. The
secret key never goes on this repository, a build machine or CI.

**Once: make the key.**

```
minisign -G -p pickaxe-release.pub -s pickaxe-release.key
```

Give it a strong password and keep a backup of `pickaxe-release.key` that is
also offline. The second line of `pickaxe-release.pub` (it starts with
`RW`) is the public key. Put it in `TRUSTED_KEYS` in `src/update/trust.rs`
in a normal reviewed commit. Releases from that version on can update by
themselves. That first version itself is installed by hand, because older
versions have no key.

**Each release.** After the release workflow has published the release:

1. Download `SHA256SUMS.txt` and the archives. Check them:
   `sha256sum -c SHA256SUMS.txt`, and the build provenance with
   `gh attestation verify <archive> --repo CyberAshven/pickaxe-miner`.
   Sign only a release you checked.
2. On the offline computer, sign the checksum file:

   ```
   minisign -Sm SHA256SUMS.txt -s pickaxe-release.key -t "pickaxe-miner-v0.0.5"
   ```

   This writes `SHA256SUMS.txt.minisig`. The trusted comment (`-t`) is
   signed too, so name the release in it.
3. Check the signature: `minisign -Vm SHA256SUMS.txt -p pickaxe-release.pub`.
4. Upload it: `gh release upload pickaxe-miner-v0.0.5 SHA256SUMS.txt.minisig`.

A release whose download set is rebuilt later gets a new `SHA256SUMS.txt`,
which needs a new signature.

**Changing the key.** Add the new public key next to the old one in
`TRUSTED_KEYS` and release that version signed with the old key. Sign later
releases with the new key, then remove the old key in a later version. If a
secret key is lost or exposed, remove its public key in a release that you
sign with the remaining key. Without one, users install that release by
hand.

**P2Pool v2.** `P2POOL_TRUSTED_KEYS` in the same file does the same for
P2Pool's releases, if they publish `SHA256SUMS` (or `SHA256SUMS.txt`) and its
`.minisig`. When a key is set there, such a release installs only when its
signature verifies and its archive matches. Until then, P2Pool installs
against its published `.sha256` alone and shows as unsigned.

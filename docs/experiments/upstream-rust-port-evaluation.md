# Upstream-derived Rust backend experiment

Pickaxe consumes `ufsecp-core` from upstream UltrafastSecp256k1 `v4.8.0`
(`9789e74e53023bd725d5fed0dfe111fe34204497`). The crate is a direct MIT port of
upstream public field/scalar/point arithmetic for portable CPU and NVIDIA GPU.
It is distinct from the independent Pickaxe Rust engine in `rust-engine/src`.
Both implementations remain available; the validated upstream-derived Rust backend is now the default CUDA miner.

The port's source, independent oracle tests, provenance and scope live in
[`rust/ufsecp-core`](https://github.com/shrec/UltrafastSecp256k1/tree/v4.8.0/rust/ufsecp-core).
It uses Rust with inline PTX for the original GPU carry chains, without a C++
runtime. This is a subset of the library, not a Rust rewrite of every upstream
signature protocol, CT engine, GLV path or hardware backend.

Pickaxe keeps transaction hashing, nonce control, GPU scheduling and its
specialized fixed-key Montgomery multiplication. CPU reward signing still
uses RustCrypto k256: the new variable-time public backend must not process
funded wallet keys. The upstream generic Barrett scalar implementation is
included and tested on CPU and GPU even though the miner retains its faster
fixed-key specialization.

## Reproduce

```powershell
./tools/build-rust-kernels.ps1 -Architecture sm_120
cargo build --locked --release
```

The default `build-rust-kernels.ps1` command builds the upstream-derived
Rust engine, matching the default host build. Use `-Upstream:$false` only
for the independent Pickaxe Rust engine. Both emit `cuda/build/photon_rust.ptx`; preserve each
artifact and its hash when comparing them. Build for the target GPU, and
distribute the exact tested PTX with the matching executable.
Do not infer which engine a previously built PTX contains from its filename.

For the established offline mining oracle and matched comparison, build the
host test executable with `--no-default-features --features incremental-k` (without `rust-engine`).
Stop the one live TUI normally, run tests exclusively, and restore exactly one
TUI afterward:

```powershell
cargo test --locked --release --no-default-features --features incremental-k incremental_k_rust_correctness -- --ignored --nocapture --test-threads=1
node tools/reward-policy-vm/photon-layout.mjs artifacts/incremental-k/rust-vectors.json
cargo test --locked --release --no-default-features --features incremental-k incremental_k_rust_comparison -- --ignored --nocapture --test-threads=1
```

The upstream crate README contains the separate raw GPU arithmetic probe.
Tests use synthetic keys and do not broadcast transactions.

## Initial results

On the local RTX 5070 Ti Laptop GPU, driver 616.92, the port passed 13,920
independently reconstructed mining candidates and 216 BCH 2026 VM cases
(103 accepted / 113 rejected, checked under standard policy and consensus).
The separate upstream GPU probe passed 773 boundary/random vectors, including
generic scalar multiplication/inversion and full-width generator multiplication.
Host debug/release tests checked 1,539 field and 1,539 scalar vectors against
BigUint and public points against libsecp256k1.

| Matched session | Baseline MH/s | Port MH/s | Change |
|---|---:|---:|---:|
| Original Pickaxe | 114.5414 | 122.0914 | +6.59% |
| Native upstream at `5536321b` | 114.7347 | 119.7729 | +4.39% |

Each comparison uses eight alternating 12-second trials after 45 seconds
warmup, with one second settling, 565,248 candidates/batch, 32 points/walk lane
and 16 inversions/batch lane. Aggregate rates use total candidates / total
elapsed time. No compilation or second miner runs during timing. All trials,
including clock fluctuations, are retained. These are end-to-end mining rates;
they are not isolated library benchmarks or proof of performance on other GPUs.

## Pinned package confirmation

| Final matched session | Baseline MH/s | Port MH/s | Change |
|---|---:|---:|---:|
| Original Pickaxe | 114.2391 | 123.1706 | +7.82% |
| Native upstream at `5536321b` | 115.2049 | 120.4858 | +4.58% |

[Every timed trial and its metadata](upstream-rust-port-results.json) is retained,
including clock fluctuations. The pinned PTX SHA-256 is
`b2081dc6a02bf0db86d83fd3b86879901087157ef6ef92ca1f92a449327247da`.
Both final sessions used this same artifact. The GPU probe, mining oracle and
VM checks passed again on the pinned package. Pickaxe's all-feature suite passed
266 tests, with 21 explicit ignores and one physical wgpu test filtered; existing
CUDA full-pipeline/RFC6979 tests executed on the GPU. Formatting, lint and the
experimental release build passed locally.

The final Rust 1.98 Clippy cleanup rebuilt PTX as
`8e0df066f08e4d0cc5d1f2c1f6343fe268cae01dff05cccc13a951472e38d1c1`.
A raw-byte comparison found only the RFC6979 helper changed; all incremental
mining kernels and their arithmetic/hash functions remained byte-identical to
the timed artifact. The physical GPU probe, mining oracle, VM cases and normal
suite passed again, including RFC6979. Timings were not repeated for this
helper-only change. The JSON records both artifacts separately.

Pickaxe's [complete CI run](https://github.com/CyberAshven/pickaxe-miner/actions/runs/36318379441)
passed Windows/Linux checks, HIP artifact validation, BCH VM validation, and
SM 7.5/12.0 compilation for both Rust backends.

The upstream Rust crate passed Windows/Linux CI and SM 7.5/12.0 compilation.
The native regression suite produced 437 passing test processes after correcting
Windows source-cwd and UTF-8 test setup. One optional OpenSSL interoperability
check remains unavailable (advisory exit 77); optional Python coincurve/noble
comparisons were unavailable. The original CTest invocation was not fully green,
and no native source/test policy was altered to hide this limitation.

The validated upstream-derived Rust CUDA backend is selected by default. The
independent historical sources were kept in
`reference/legacy-engine-by-cyberashven/` (removed on 2026-11-20; see commit 9985f7c, the last dev commit that has it). The pin has since moved
to an accepted upstream release; see [Upstream v4.8.0 pin](#upstream-v480-pin). This work
does not establish a CPU performance improvement or replace the existing
constant-time Rust signer.

The promotion checks additionally passed 267 host/GPU tests, full mining
candidate reconstruction, and GPU-to-host winner verification. The executable
benchmark now uses the same search initialization as live mining; a 30-second
smoke run measured 123.8874 MH/s. That single run is not a controlled A/B result.
Live network submission and packaged executable checks are tracked on the
[promotion PR](https://github.com/CyberAshven/pickaxe-miner/pull/2).

## Upstream v4.8.0 pin

On 2026-12-04 the pin moved from the fork's `e346efe3` to the signed upstream
tag [`v4.8.0`](https://github.com/shrec/UltrafastSecp256k1/tree/v4.8.0/rust/ufsecp-core)
(`9789e74e53023bd725d5fed0dfe111fe34204497`). `e346efe3` is an ancestor of the
tag, and between them `rust/ufsecp-core` changes only `RESULTS.md` and
`mining-results.json`. Source, manifest, lockfile and public API are unchanged;
the crate stays `publish = false` and the PTX toolchain stays
`nightly-2026-04-02`.

Artifacts built on Linux from one Pickaxe commit, differing only in the pin:

| Artifact | `e346efe3` SHA-256 | `v4.8.0` SHA-256 |
|---|---|---|
| `photon_rust.ptx` (sm_120) | `39a3870cd057569ac4d36d7171dde820f77d0dbc689d6aedc685ccffb6d30af5` | `34e586862fab34af36c1274e153b409a7eb5f90b9978e49ef1a912e7103122f7` |
| `electric_rust.ptx` | `a77f3a669345de3af63156703248b674f551d7e5e15c9733d2d3ed895b6cd0d0` | same |
| `photon_rust.hsaco` (gfx1100) | `c1fd78bc3908611b4f1340e8e0bb1f23491af1e33d0792fd0191a4af3fdff6e5` | `55360209216848573707c603f1da8ec7bbac23a06ad186c811ca868c752caaab` |

The hashes differ only in compiler-generated names: Rust derives crate
disambiguators (`Cs…_`) and anonymous-global hashes from a dependency's source
URL and revision. With those renamed consistently the two PTX files are
identical, instruction for instruction. Every loaded section of the HIP code
object (`.text`, `.rodata`, `.note`, `.dynsym`) is byte-identical; only
`.strtab` names differ. ELECTRIC does not use the crate, and the host
executable does not depend on it (it is absent from the root `Cargo.lock`), so
wgpu, OpenCL and the CPU paths are unaffected.

Matched end-to-end A/B on an RTX 5060 Ti, driver 580.196.07: one host
executable, `pickaxe benchmark --backend cuda --intensity 100`, a 45-second
warm-up, then eight rounds of alternating 20-second trials (order swapped each
round, one second settling). Aggregate = total candidates / total elapsed; no
trial was removed.

| Round | `e346efe3` (M candidates/s) | `v4.8.0` |
|---|---:|---:|
| 1 | 1344.10 | 1343.17 |
| 2 | 1346.35 | 1346.15 |
| 3 | 1345.76 | 1343.70 |
| 4 | 1346.30 | 1345.53 |
| 5 | 1336.38 | 1346.50 |
| 6 | 1336.70 | 1346.11 |
| 7 | 1342.88 | 1343.96 |
| 8 | 1339.41 | 1342.13 |
| **Aggregate** | **1342.24** | **1344.66 (+0.18%)** |

Each side was faster in four rounds: parity, as identical instructions should
give. Further checks on the new pin: `rust-engine` tests with `upstream-rust`
(10 passed); CUDA `self-test` on both pins with identical settlement txids; HIP
artifact verification for gfx1100; and the default host suite, 1,156 passed and
34 ignored. Its one failure, `several_gpus_share_job_changes_pauses_and_stop_if_wgpu_present`,
needs a second wgpu adapter (`wgpu:1: no hardware WGPU adapter`) that this
machine lacks. No AMD GPU was available, so HIP still has no end-to-end baseline.

## Engine consistency

The fork's `e346efe3` crate source, manifest and lockfile are identical to those
in [upstream PR #444 at `c422cf39`](https://github.com/shrec/UltrafastSecp256k1/pull/444)
and in upstream `v4.8.0`, which `rust-engine/Cargo.lock` now selects.

The v0.0.1 archives from `a574126` contain the same Rust CUDA instructions and
constants. Comparing their complete PTX after normalizing line endings and
consistently renaming seven compiler-generated build identifiers gives identical
text. Their original file hashes differ:

| Archive | `photon_rust.ptx` SHA-256 |
|---|---|
| Windows | `8e0df066f08e4d0cc5d1f2c1f6343fe268cae01dff05cccc13a951472e38d1c1` |
| Linux | `2f5a40ebd69b9c81e7a6e692153cf9ab2a8ded7c75e9d83d4b33557e655181bf` |

The source-build script defaults to the same upstream-derived engine as Cargo;
CI exercises that default and the explicit independent-engine option on both
compiled architectures. Equal source and settings do not guarantee equal MH/s:
compare warmed, sustained throughput on the same GPU, driver, power and cooling
conditions. The release kernels target SM 12.0; other architectures require
appropriate builds and physical validation.

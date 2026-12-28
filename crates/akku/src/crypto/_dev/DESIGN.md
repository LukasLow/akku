# crypto — design record

Status: G1 proposal (2026-12-27). Nothing is implemented. G2 (research and
public API) and later gates follow on `lib/crypto` per
`.agents/workflows/NewLib.md`.

## Purpose

Add the first small slice of `akku::crypto::hash`: SHA-256 and SHA-512.
Applications can calculate interoperable content fingerprints via a Go-like
API without exposing third-party crate types. The roadmap reserves the crypto
family; later authenticated protocols and PDF support need vetted primitives.
An unkeyed digest is not authentication or suitable password storage.

## Non-goals

- No new hash implementation, MD5, SHA-1, password hashing, MAC, random
  generator, encryption, signatures, key derivation, TLS or PDF decryption.
- No foreign public types, FIPS certification or promise of secret state
  zeroization. No OS access or networking in this slice.
- No dependency, public API, module export, release or implementation in G1.

## Namespace

The existing `akku::crypto` family owns `hash`, `aead`, `sign`, `kem`,
`kdf` and `rand` (see `Namespace.md`). Begin with `hash`: a one-shot digest
and incremental state for SHA-256 and SHA-512. Exact names, types, ownership,
error semantics and limits are G2 decisions. Use a single opt-in `crypto`
feature; default and `native` stay dependency-free. Preserve the existing
`full` feature contract until separately reviewed. No additional akku crate.

## Equivalents

- Go: [crypto/sha256](https://pkg.go.dev/crypto/sha256) and
  [crypto/sha512](https://pkg.go.dev/crypto/sha512).
- Rust: [std::hash](https://doc.rust-lang.org/std/hash/index.html) is the
  standard hashing-trait boundary, not a cryptographic digest API;
  [RustCrypto sha2](https://docs.rs/sha2/0.10.9/) supplies the candidate backend.
- Python: [hashlib](https://docs.python.org/3/library/hashlib.html).

G2 will compare fixed-size byte-array output and a typed incremental state
with explicit finalization, without unbounded message buffering.

## Dependencies

Proposed temporary `adapter` (not installed or approved):
`sha2 = { version = "=0.10.9", default-features = false, optional = true }`.
[The exact published manifest](https://docs.rs/crate/sha2/0.10.9/source/Cargo.toml)
lists MIT OR Apache-2.0, a pure-Rust SHA-2 implementation and optional assembly,
OID and std features. No explicit assembly, OID or std feature is needed for
this adapter. The
[upstream changelog](https://docs.rs/sha2/0.10.9/source/CHANGELOG.md)
records an MSRV of 1.57 from 0.10.6; verify the exact locked graph against
akku's Rust 1.85 gate. The
[latest 0.11.3 manifest](https://docs.rs/crate/sha2/0.11.3/source/Cargo.toml)
requires Rust 1.88 and is not compatible with that gate.

The [RustSec sha2 listing](https://rustsec.org/packages/sha2.html) records
[RUSTSEC-2021-0100](https://rustsec.org/advisories/RUSTSEC-2021-0100.html):
incorrect multi-block AVX2 results in 0.9.7, fixed in 0.9.8. This review is
not an audit of the selected version or its transitive graph. G2 must pin
and inspect the actual lockfile and feature tree, check license compatibility
and current advisories with cargo deny/audit, and verify MSRV/platform builds
before selecting the implementation.

[ring 0.17.14](https://docs.rs/crate/ring/0.17.14/source/Cargo.toml) is an
alternative (MSRV 1.66, native build and multiple license notices). Avoid
its additional toolchain and feature overhead for digest-only scope unless
the primary candidate fails the gates. Rustls belongs under the separate
`akku::tls` module, not as a digest dependency. Never write a replacement
cryptographic core merely to reduce dependency count.

## Suggested delivery and test plan

After owner approval at G1, research and API approval at G2, follow G3-G6:
public-seam tests first, implementation, independent audit, integration and
commit gate. Use independent known-answer vectors for empty, short and
multi-block input; check chunk boundaries at and around the SHA-2 block sizes,
one-shot/incremental equality, reset/finalize semantics if approved, and
borrowed input. Do not retain arbitrary input or promise constant-time
equality on raw digest arrays. Test the default and native feature graphs
remain dependency-free; test the explicit crypto feature on Rust 1.85 and
supported platforms. All local build/test/lint commands must use smd. A
failure in dependency, security, MSRV or platform verification blocks
implementation and returns to G2.

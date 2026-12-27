# crypto — deferred candidates

Status: G1 proposal. No implementation or API approval yet.

- [ ] G2: verify exact SHA-2 adapter dependency graph, licenses, advisories
  and MSRV; compare alternatives, define API, state ownership and limits.
- [ ] G3-G6: independent known-answer tests, implementation, audit and
  integration for SHA-256/SHA-512 under `crypto::hash`.
- [ ] Separate reviewed proposals: additional digest algorithms, MAC,
  random bytes, AEAD, signing, key encapsulation and KDF.
- [ ] Later: safe backend replacement only with evidence, no handwritten
  unaudited primitives. Password hashing and TLS remain separate modules.

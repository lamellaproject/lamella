# lamella-tls-roots

The bundled system root-certificate store: the public web's Certificate Authorities, so a device
TLS client can validate an ordinary server's certificate chain (`VerifyMode::SystemRoots`) instead
of requiring a pinned certificate. A firmware that wants system-root trust links this crate and
registers its lookup with the device TLS backend (`lamella_tls_mbedtls::set_system_roots`).

## What it is, and the source

`src/roots.der` is the concatenated DER of every root in the **Mozilla CA certificate store**, and
`src/bundle.rs` is a subject-DN index over it (sorted, for a binary search). Both are **generated**
by `lamella-tls-roots-gen`, the host tool in the crate of that name beside this one, from the
official curl distribution of the Mozilla store:

- Upstream: <https://curl.se/ca/cacert.pem> (curl's `mk-ca-bundle.pl` extract of Mozilla NSS's
  `certdata.txt`). Fetched when regenerating; the `.pem` itself is **not committed**
  (`gen/.gitignore`) -- only the generated `roots.der` + `bundle.rs` are, exactly as the Unicode
  tables are generated.
- The snapshot date is carried in the crate as `MOZILLA_SNAPSHOT` (from the bundle's own
  "Certificate data from Mozilla as of" line).

## Source and license

The certificates come from the Mozilla CA certificate store (NSS `certdata.txt`), as curl
redistributes it in `cacert.pem`. The store is published under the Mozilla Public License 2.0
(MPL-2.0), so `src/roots.der` and `src/bundle.rs`, which is generated from it, are under the
MPL-2.0: see `LICENSE-MPL` in this directory, and the notice at the top of `bundle.rs`.

## Refresh cadence -- IMPORTANT for device longevity

A baked bundle is a **point-in-time snapshot** and the trust store is a living thing:

- Mozilla revises the store with roughly every Firefox release (about every 4-6 weeks); curl
  publishes a new `cacert.pem` on a similar cadence (a few times a quarter). Roots are **added**
  (a new CA), **removed / distrusted** (a CA that misbehaved), and every root also **expires** --
  several roots in any snapshot expire within a few years of it.
- Practical guidance for firmware authors:
  - **Refresh periodically.** Regenerate this crate (`lamella-tls-roots-gen` after re-fetching
    `cacert.pem`, as below) and reflash on a cadence you can sustain -- at minimum before a
    bundled root you rely on expires. `MOZILLA_SNAPSHOT` tells tooling how old the baked store is
    so a build/deploy step can warn past a chosen staleness threshold.
  - **Prefer pinning for long-lived, single-endpoint devices.** If a device only ever talks to one
    service you control, pin that service's certificate (`VerifyMode::PinnedCert`) rather than
    carrying the whole web's roots -- it never goes stale against a store you don't control, saves
    the flash the store takes, and is the tighter trust decision. System-roots is for a device that must
    reach arbitrary public servers.
  - A **clockless** board additionally cannot check the roots' validity windows; see the
    `surface.net.tls.clock` knob (skip-with-warning) -- but a real clock is the correct answer.

## RAM: the lazy lookup

The device mbedTLS pool (`DEVICE_POOL_BYTES` in `lamella-tls-mbedtls`) is far too small to parse
the whole store at once. So the device does not: `roots_for_issuer(issuer_dn)` returns only the
root(s) whose subject matches a peer chain's issuer, and mbedTLS's trusted-cert callback parses
just those (usually one) per handshake. The full store stays flash-resident DER; only the matching root is ever in RAM.

## Regenerate

From this crate's directory:

```text
curl -sS -o gen/cacert.pem https://curl.se/ca/cacert.pem
cargo run -p lamella-tls-roots-gen -- gen/cacert.pem src   # rewrites src/roots.der + src/bundle.rs
cargo test -p lamella-tls-roots -p lamella-tls-roots-gen
```

The tool replaces the two files only after every certificate in `cacert.pem` has parsed, and the
same `cacert.pem` always gives the same bytes.

# lamella-tls-mbedtls

The DEVICE-side implementation of the interpreter's `TlsBackend` crypto seam
(`lamella_cil_runtime::tls`): a pure byte-transform TLS 1.2 client engine over a vendored
mbedTLS, for boards whose firmware runs TLS on the main MCU (the `managed` arm of the
`surface.net.tls` knob; WiFi modules with on-module TLS are the `module` arm).

## Vendored library

`vendor/mbedtls` is Mbed TLS **3.6.8** (the 3.6 LTS line), `include/` + `library/` +
`LICENSE` only, taken verbatim from the official release file:

- source: `https://github.com/Mbed-TLS/mbedtls/releases/download/mbedtls-3.6.8/mbedtls-3.6.8.tar.bz2`
- archive SHA-256: `bc54b818e87f49c0b3281dd85d24adaede0e63b4e822e3fbd49c005a38b9595b`
- license: used under Apache-2.0, one of the two licenses Mbed TLS offers
  (`Apache-2.0 OR GPL-2.0-or-later`; see `vendor/mbedtls/LICENSE`)

The build profile lives in `csrc/lamella_mbedtls_config.h` (TLS 1.2 client, ECDHE/RSA +
AES-GCM + SHA-2, P-256/P-384, no filesystem). Certificate validity windows are checked against
the wall clock the embedder registers with `set_time_source`. `csrc/lamella_tls_shim.c`
wraps the library in a handle-based opaque-pointer API so the Rust side needs no bindgen.

## Client certificates

A client configuration can carry an identity (`client_config_identity`): a certificate chain, leaf
first, and the leaf's private key, each as PEM or DER, with the key in PKCS#8, PKCS#1 or SEC1. The
client presents it when a server asks for a certificate, which is how cloud IoT services
authenticate their X.509 devices. The engine checks that the key belongs to the leaf before it
stores the configuration, so a mismatched pair is refused by name rather than at the server. An
encrypted key is not read.

On a device the mbedTLS pool is `DEVICE_POOL_BYTES`. `pool_peak_bytes` reports the most it has held
since `reset_pool_peak`. On a host build of this engine, every mutual handshake the tests measure,
an EC P-256 or an RSA-2048 client certificate to a server with an EC or an RSA leaf, peaks below
`DEVICE_POOL_BYTES`, and a host's peak is the larger: its 64-bit pointers and sizes make mbedTLS's
structures larger than a board's.

## Toolchain

Bare-metal targets need an ARM cross C compiler: `LAMELLA_ARM_GCC`, else
`arm-none-eabi-gcc` on PATH. MSYS2 packages one
(`pacman -S mingw-w64-ucrt-x86_64-arm-none-eabi-gcc mingw-w64-ucrt-x86_64-arm-none-eabi-newlib`),
but the build does not look in MSYS2's directory itself: point `LAMELLA_ARM_GCC` at it, or put its
`bin` directory on PATH.
Host builds (the seam conformance tests) use the platform C compiler.

## Embedder contract

Register hardware entropy and the wall clock BEFORE creating sessions, then install the backend:

```rust,ignore
lamella_tls_mbedtls::set_entropy_source(trng_fill);
lamella_tls_mbedtls::set_time_source(unix_seconds);
vm.set_tls_backend(Box::new(lamella_tls_mbedtls::MbedTlsDevice::new()));
```

Without an entropy source every configuration fails (no handshake with weak keys). The time
source is the current time in Unix seconds, from the same clock the managed `SystemClock`
keeps. Without one the clock reads 0, and the session's clock policy decides what a certificate's
dates then mean (see `set_time_source`).

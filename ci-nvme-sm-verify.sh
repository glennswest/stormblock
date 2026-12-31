#!/bin/bash
# ci-nvme-sm-verify.sh — the TLS of `crypto_profile = "china-sm"` against
# another implementation of RFC 8998 (#874): Tongsuo's `openssl` command,
# built here from a pinned commit, as TLS client (its own key share, and after
# a HelloRetryRequest) and as TLS server.
#
#   sc-build 'bash ci-nvme-sm-verify.sh'
# Needs: cargo, git, perl, make, a C compiler. A missing one is a failure, not
# a pass.
set -euo pipefail

TAG=8.5.0
COMMIT=80cfbe3eb194a4d30da90742273c305ad4d096be
ROOT=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$ROOT/tmp"
export TMPDIR="$ROOT/tmp"
W=$(mktemp -d "$TMPDIR/ci-nvme-sm.XXXXXX")
trap 'rm -rf "$W"' EXIT

git clone -q --depth 1 -b "$TAG" https://github.com/Tongsuo-Project/Tongsuo "$W/tongsuo"
[ "$(git -C "$W/tongsuo" rev-parse HEAD)" = "$COMMIT" ] || { echo "FAIL: Tongsuo $TAG is not $COMMIT"; exit 1; }
# After a HelloRetryRequest `s_client` drops a `-psk_session` key: it compares
# the digest's address, and the library's fetched SM3 is not the built-in one
# (OpenSSL's s_client does the same). Compared by type here; the command alone
# is changed, not the library.
APP="$W/tongsuo/apps/s_client.c"
sed -i 's/SSL_CIPHER_get_handshake_digest(cipher) != md)/EVP_MD_get_type(SSL_CIPHER_get_handshake_digest(cipher)) != EVP_MD_get_type(md))/' "$APP"
[ "$(grep -c 'EVP_MD_get_type(md))' "$APP")" = 1 ] || { echo "FAIL: s_client.c is not as expected"; exit 1; }
(
    cd "$W/tongsuo"
    ./config no-shared no-tests no-module >"$W/build.log" 2>&1 &&
        make -j"$(nproc)" build_programs >>"$W/build.log" 2>&1
) || { tail -30 "$W/build.log"; echo "FAIL: Tongsuo did not build"; exit 1; }
export STORMBLOCK_TONGSUO="$W/tongsuo/apps/openssl"
"$STORMBLOCK_TONGSUO" version

cd "$ROOT"
cargo test --locked --lib target::nvmeof::tls::tests::tongsuo_agrees -- --exact --nocapture 2>&1 | tee "$W/test.log"
grep -q '^test result: ok. 1 passed' "$W/test.log" && ! grep -q SKIPPED "$W/test.log" ||
    { echo "FAIL: the handshake test did not run"; exit 1; }
echo "ALL PASS"

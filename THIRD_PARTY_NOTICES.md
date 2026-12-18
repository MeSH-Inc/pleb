# Third-Party Notices

`pleb` is distributed under the MIT License (see `LICENSE`). Prebuilt release archives and source builds incorporate or derive from the following third-party components:

## 1. wick (`wickproject/wick`)

- Upstream: https://github.com/wickproject/wick
- License: MIT License
- Copyright (c) 2026 Pseudo Anonymous, Inc.

## 2. Chromium Cronet (`libcronet.a` / `libcronet.so` via `MeSH-Inc` mirror / `SagerNet/cronet-go`)

Prebuilt Cronet release archives link Chromium 154.0.8037.49 Cronet binaries pinned in `data/native-deps.json` (mirrored on `MeSH-Inc/pleb` release `native-cronet-154.0.8037.49`, built from the BSD-3-Clause `SagerNet/naiveproxy` Chromium fork pinned by `SagerNet/cronet-go` commit `2767273ce7ab`, https://github.com/SagerNet/cronet-go). Only the BSD-3-Clause Chromium/Cronet C/C++ library (`libcronet.a` / `libcronet.so`) is linked; none of `cronet-go`'s GPLv3 Go bindings are included or linked.

Chromium is distributed under the BSD 3-Clause License:

```text
Copyright 2015 The Chromium Authors. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

   * Redistributions of source code must reproduce the above copyright
notice, this list of conditions and the following disclaimer.
   * Redistributions in binary form must reproduce the above
copyright notice, this list of conditions and the following disclaimer
in the documentation and/or other materials provided with the
distribution.
   * Neither the name of Google Inc. nor the names of its
contributors may be used to endorse or promote products derived from
this software without specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
OWNER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

Chromium Cronet embeds BoringSSL (ISC/OpenSSL/SSLeay permissive licenses) and standard Chromium networking dependencies governed by the Chromium license files at https://chromium.googlesource.com/chromium/src/+/refs/tags/154.0.8037.49/LICENSE.

## 3. Rust Crate Dependencies (Pinned in `Cargo.lock`)

All 148 direct and transitive Rust crates pinned in `Cargo.lock` are distributed under permissive licenses audited by `deny.toml` (`cargo-deny`):

| Crate | Version | License | Source |
| :--- | :--- | :--- | :--- |
| `adler2` | `2.0.1` | `0BSD OR MIT OR Apache-2.0` | https://github.com/oyvindln/adler2 |
| `aho-corasick` | `1.1.5` | `Unlicense OR MIT` | https://github.com/BurntSushi/aho-corasick |
| `anstyle` | `1.0.14` | `MIT OR Apache-2.0` | https://github.com/rust-cli/anstyle.git |
| `anyhow` | `1.0.105` | `MIT OR Apache-2.0` | https://github.com/dtolnay/anyhow |
| `base64` | `0.22.1` | `MIT OR Apache-2.0` | https://github.com/marshallpierce/rust-base64 |
| `bit-set` | `0.8.0` | `Apache-2.0 OR MIT` | https://github.com/contain-rs/bit-set |
| `bit-vec` | `0.8.0` | `Apache-2.0 OR MIT` | https://github.com/contain-rs/bit-vec |
| `bitflags` | `2.11.0` | `MIT OR Apache-2.0` | https://github.com/bitflags/bitflags |
| `bstr` | `1.14.0` | `MIT OR Apache-2.0` | https://github.com/BurntSushi/bstr |
| `bytes` | `1.11.1` | `MIT` | https://github.com/tokio-rs/bytes |
| `cc` | `1.2.57` | `MIT OR Apache-2.0` | https://github.com/rust-lang/cc-rs |
| `cfg-if` | `1.0.4` | `MIT OR Apache-2.0` | https://github.com/rust-lang/cfg-if |
| `clap` | `4.6.0` | `MIT OR Apache-2.0` | https://github.com/clap-rs/clap |
| `clap_builder` | `4.6.0` | `MIT OR Apache-2.0` | https://github.com/clap-rs/clap |
| `clap_derive` | `4.6.0` | `MIT OR Apache-2.0` | https://github.com/clap-rs/clap |
| `clap_lex` | `1.1.0` | `MIT OR Apache-2.0` | https://github.com/clap-rs/clap |
| `core-foundation` | `0.10.1` | `MIT OR Apache-2.0` | https://github.com/servo/core-foundation-rs |
| `core-foundation-sys` | `0.8.7` | `MIT OR Apache-2.0` | https://github.com/servo/core-foundation-rs |
| `crc32fast` | `1.5.0` | `MIT OR Apache-2.0` | https://github.com/srijs/rust-crc32fast |
| `displaydoc` | `0.2.5` | `MIT OR Apache-2.0` | https://github.com/yaahc/displaydoc |
| `dyn-clone` | `1.0.20` | `MIT OR Apache-2.0` | https://github.com/dtolnay/dyn-clone |
| `errno` | `0.3.14` | `MIT OR Apache-2.0` | https://github.com/lambda-fairy/rust-errno |
| `fancy-regex` | `0.19.2` | `MIT` | https://github.com/fancy-regex/fancy-regex |
| `fastrand` | `2.3.0` | `Apache-2.0 OR MIT` | https://github.com/smol-rs/fastrand |
| `find-msvc-tools` | `0.1.9` | `MIT OR Apache-2.0` | https://github.com/rust-lang/cc-rs |
| `flate2` | `1.1.9` | `MIT OR Apache-2.0` | https://github.com/rust-lang/flate2-rs |
| `form_urlencoded` | `1.2.3` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url |
| `getrandom` | `0.2.17` | `MIT OR Apache-2.0` | https://github.com/rust-random/getrandom |
| `hayro-ccitt` | `0.4.0` | `Apache-2.0 OR MIT` | https://github.com/LaurenzV/hayro |
| `hayro-cmap` | `0.1.2` | `Apache-2.0 OR MIT` | https://github.com/LaurenzV/hayro |
| `hayro-jbig2` | `0.3.1` | `Apache-2.0 OR MIT` | https://github.com/LaurenzV/hayro |
| `hayro-jpeg2000` | `0.3.5` | `Apache-2.0 OR MIT` | https://github.com/LaurenzV/hayro |
| `hayro-postscript` | `0.2.0` | `Apache-2.0 OR MIT` | https://github.com/LaurenzV/hayro |
| `hayro-syntax` | `0.7.2` | `Apache-2.0 OR MIT` | https://github.com/LaurenzV/hayro |
| `heck` | `0.5.0` | `MIT OR Apache-2.0` | https://github.com/withoutboats/heck |
| `html5ever` | `0.39.0` | `MIT OR Apache-2.0` | https://github.com/servo/html5ever |
| `hypher` | `0.1.8` | `MIT OR Apache-2.0` | https://github.com/typst/hypher |
| `icu_collections` | `2.1.1` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `icu_locale_core` | `2.1.1` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `icu_normalizer` | `2.1.1` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `icu_normalizer_data` | `2.1.1` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `icu_properties` | `2.1.2` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `icu_properties_data` | `2.1.2` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `icu_provider` | `2.1.1` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `idna` | `1.1.0` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url/ |
| `idna_adapter` | `1.2.1` | `Apache-2.0 OR MIT` | https://github.com/hsivonen/idna_adapter |
| `itoa` | `1.0.18` | `MIT OR Apache-2.0` | https://github.com/dtolnay/itoa |
| `libc` | `0.2.183` | `MIT OR Apache-2.0` | https://github.com/rust-lang/libc |
| `litemap` | `0.8.1` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `lock_api` | `0.4.14` | `MIT OR Apache-2.0` | https://github.com/Amanieu/parking_lot |
| `log` | `0.4.29` | `MIT OR Apache-2.0` | https://github.com/rust-lang/log |
| `markup5ever` | `0.39.0` | `MIT OR Apache-2.0` | https://github.com/servo/html5ever |
| `memchr` | `2.8.0` | `Unlicense OR MIT` | https://github.com/BurntSushi/memchr |
| `miniz_oxide` | `0.8.9` | `MIT OR Zlib OR Apache-2.0` | https://github.com/Frommi/miniz_oxide/tree/master/miniz_oxide |
| `mio` | `1.2.4` | `MIT` | https://github.com/tokio-rs/mio |
| `new_debug_unreachable` | `1.0.6` | `MIT` | https://github.com/mbrubeck/rust-debug-unreachable |
| `once_cell` | `1.21.4` | `MIT OR Apache-2.0` | https://github.com/matklad/once_cell |
| `openssl-probe` | `0.2.1` | `MIT OR Apache-2.0` | https://github.com/rustls/openssl-probe |
| `parking_lot` | `0.12.5` | `MIT OR Apache-2.0` | https://github.com/Amanieu/parking_lot |
| `parking_lot_core` | `0.9.12` | `MIT OR Apache-2.0` | https://github.com/Amanieu/parking_lot |
| `percent-encoding` | `2.3.2` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url/ |
| `phf` | `0.13.1` | `MIT` | https://github.com/rust-phf/rust-phf |
| `phf_codegen` | `0.13.1` | `MIT` | https://github.com/rust-phf/rust-phf |
| `phf_generator` | `0.13.1` | `MIT` | https://github.com/rust-phf/rust-phf |
| `phf_shared` | `0.13.1` | `MIT` | https://github.com/rust-phf/rust-phf |
| `pin-project-lite` | `0.2.19` | `Apache-2.0 OR MIT` | https://github.com/taiki-e/pin-project-lite |
| `potential_utf` | `0.1.4` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `precomputed-hash` | `0.1.1` | `MIT` | https://github.com/emilio/precomputed-hash |
| `proc-macro2` | `1.0.106` | `MIT OR Apache-2.0` | https://github.com/dtolnay/proc-macro2 |
| `pulldown-cmark` | `0.13.6` | `MIT` | https://github.com/raphlinus/pulldown-cmark |
| `quick-xml` | `0.42.0` | `MIT` | https://github.com/tafia/quick-xml |
| `quote` | `1.0.45` | `MIT OR Apache-2.0` | https://github.com/dtolnay/quote |
| `redox_syscall` | `0.5.18` | `MIT` | https://gitlab.redox-os.org/redox-os/syscall |
| `ref-cast` | `1.0.27` | `MIT OR Apache-2.0` | https://github.com/dtolnay/ref-cast |
| `ref-cast-impl` | `1.0.27` | `MIT OR Apache-2.0` | https://github.com/dtolnay/ref-cast |
| `regex` | `1.13.2` | `MIT OR Apache-2.0` | https://github.com/rust-lang/regex |
| `regex-automata` | `0.4.19` | `MIT OR Apache-2.0` | https://github.com/rust-lang/regex |
| `regex-syntax` | `0.8.12` | `MIT OR Apache-2.0` | https://github.com/rust-lang/regex |
| `ring` | `0.17.14` | `Apache-2.0 AND ISC` | https://github.com/briansmith/ring |
| `rustc-hash` | `2.1.1` | `Apache-2.0 OR MIT` | https://github.com/rust-lang/rustc-hash |
| `rustls` | `0.23.46` | `Apache-2.0 OR ISC OR MIT` | https://github.com/rustls/rustls |
| `rustls-native-certs` | `0.8.3` | `Apache-2.0 OR ISC OR MIT` | https://github.com/rustls/rustls-native-certs |
| `rustls-pki-types` | `1.14.0` | `MIT OR Apache-2.0` | https://github.com/rustls/pki-types |
| `rustls-webpki` | `0.103.17` | `ISC` | https://github.com/rustls/webpki |
| `schannel` | `0.1.29` | `MIT` | https://github.com/steffengy/schannel-rs |
| `schemars` | `1.2.3` | `MIT` | https://github.com/GREsau/schemars |
| `schemars_derive` | `1.2.3` | `MIT` | https://github.com/GREsau/schemars |
| `scopeguard` | `1.2.0` | `MIT OR Apache-2.0` | https://github.com/bluss/scopeguard |
| `security-framework` | `3.7.0` | `MIT OR Apache-2.0` | https://github.com/kornelski/rust-security-framework |
| `security-framework-sys` | `2.17.0` | `MIT OR Apache-2.0` | https://github.com/kornelski/rust-security-framework |
| `serde` | `1.0.228` | `MIT OR Apache-2.0` | https://github.com/serde-rs/serde |
| `serde_core` | `1.0.228` | `MIT OR Apache-2.0` | https://github.com/serde-rs/serde |
| `serde_derive` | `1.0.228` | `MIT OR Apache-2.0` | https://github.com/serde-rs/serde |
| `serde_derive_internals` | `0.30.0` | `MIT OR Apache-2.0` | https://github.com/serde-rs/serde |
| `serde_json` | `1.0.157` | `MIT OR Apache-2.0` | https://github.com/serde-rs/json |
| `shlex` | `1.3.0` | `MIT OR Apache-2.0` | https://github.com/comex/rust-shlex |
| `signal-hook-registry` | `1.4.8` | `MIT OR Apache-2.0` | https://github.com/vorner/signal-hook |
| `simd-adler32` | `0.3.8` | `MIT` | https://github.com/mcountryman/simd-adler32 |
| `siphasher` | `1.0.2` | `MIT/Apache-2.0` | https://github.com/jedisct1/rust-siphash |
| `smallvec` | `1.15.1` | `MIT OR Apache-2.0` | https://github.com/servo/rust-smallvec |
| `socket2` | `0.6.3` | `MIT OR Apache-2.0` | https://github.com/rust-lang/socket2 |
| `stable_deref_trait` | `1.2.1` | `MIT OR Apache-2.0` | https://github.com/storyyeller/stable_deref_trait |
| `string_cache` | `0.9.0` | `MIT OR Apache-2.0` | https://github.com/servo/string-cache |
| `string_cache_codegen` | `0.6.1` | `MIT OR Apache-2.0` | https://github.com/servo/string-cache |
| `subtle` | `2.6.1` | `BSD-3-Clause` | https://github.com/dalek-cryptography/subtle |
| `syn` | `2.0.117` | `MIT OR Apache-2.0` | https://github.com/dtolnay/syn |
| `syn` | `3.0.10` | `MIT OR Apache-2.0` | https://github.com/dtolnay/syn |
| `synstructure` | `0.13.2` | `MIT` | https://github.com/mystor/synstructure |
| `tendril` | `0.5.0` | `MIT OR Apache-2.0` | https://github.com/servo/html5ever |
| `thiserror` | `2.0.18` | `MIT OR Apache-2.0` | https://github.com/dtolnay/thiserror |
| `thiserror-impl` | `2.0.18` | `MIT OR Apache-2.0` | https://github.com/dtolnay/thiserror |
| `tiktoken-rs` | `0.12.1` | `MIT` | https://github.com/zurawiki/tiktoken-rs |
| `tinystr` | `0.8.2` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `tokio` | `1.54.2` | `MIT` | https://github.com/tokio-rs/tokio |
| `tokio-macros` | `2.7.2` | `MIT` | https://github.com/tokio-rs/tokio |
| `tokio-rustls` | `0.26.4` | `MIT OR Apache-2.0` | https://github.com/rustls/tokio-rustls |
| `unicase` | `2.10.0` | `MIT OR Apache-2.0` | https://github.com/seanmonstar/unicase |
| `unicode-ident` | `1.0.24` | `(MIT OR Apache-2.0) AND Unicode-3.0` | https://github.com/dtolnay/unicode-ident |
| `untrusted` | `0.9.0` | `ISC` | https://github.com/briansmith/untrusted |
| `url` | `2.5.9` | `MIT OR Apache-2.0` | https://github.com/servo/rust-url |
| `utf-8` | `0.7.6` | `MIT OR Apache-2.0` | https://github.com/SimonSapin/rust-utf8 |
| `utf8_iter` | `1.0.4` | `Apache-2.0 OR MIT` | https://github.com/hsivonen/utf8_iter |
| `wasi` | `0.11.1+wasi-snapshot-preview1` | `Apache-2.0 WITH LLVM-exception OR Apache-2.0 OR MIT` | https://github.com/bytecodealliance/wasi |
| `web_atoms` | `0.2.3` | `MIT OR Apache-2.0` | https://github.com/servo/html5ever |
| `windows-link` | `0.2.1` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows-sys` | `0.52.0` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows-sys` | `0.61.2` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows-targets` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows_aarch64_gnullvm` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows_aarch64_msvc` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows_i686_gnu` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows_i686_gnullvm` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows_i686_msvc` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows_x86_64_gnu` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows_x86_64_gnullvm` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `windows_x86_64_msvc` | `0.52.6` | `MIT OR Apache-2.0` | https://github.com/microsoft/windows-rs |
| `writeable` | `0.6.2` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `yoke` | `0.8.1` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `yoke-derive` | `0.8.1` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `zerofrom` | `0.1.6` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `zerofrom-derive` | `0.1.6` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `zeroize` | `1.8.2` | `Apache-2.0 OR MIT` | https://github.com/RustCrypto/utils |
| `zerotrie` | `0.2.3` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `zerovec` | `0.11.5` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `zerovec-derive` | `0.11.2` | `Unicode-3.0` | https://github.com/unicode-org/icu4x |
| `zmij` | `1.0.21` | `MIT` | https://github.com/dtolnay/zmij |
| `zune-core` | `0.5.3` | `MIT OR Apache-2.0 OR Zlib` | https://github.com/etemesi254/zune-image |
| `zune-jpeg` | `0.5.15` | `MIT OR Apache-2.0 OR Zlib` | https://github.com/etemesi254/zune-image/tree/dev/crates/zune-jpeg |

## 4. Mozilla Public Suffix List (`data/public_suffix_list.txt.gz`)

`pleb` embeds a compressed snapshot of the Mozilla Public Suffix List (https://publicsuffix.org/) for offline cookie domain and RFC 6265bis `SameSite` evaluation. The Public Suffix List is distributed under the Mozilla Public License, v. 2.0 (https://mozilla.org/MPL/2.0/).

## 5. Optional Chromium Embedded Framework (CEF)

Prebuilt `pleb` archives do NOT bundle CEF binaries. Users who opt into installing the local CEF `v6-meta` renderer via `share/pleb/scripts/install-cef-mac.sh` or `share/pleb/scripts/install-cef-linux.sh` download official CEF minimal distributions (`154.0.34+g14c5a08+chromium-154.0.8037.98`, SHA-256 verified against `data/native-deps.json`, BSD 3-Clause License, https://github.com/chromiumembedded/cef) directly from Spotify's CEF CDN.

## 6. Embedded PDF CJK CMaps (`data/pdf_cmaps.bin.gz`)

`pleb` embeds a gzip-compressed binary snapshot of the 65 predefined Adobe CJK PDF CMap resources derived from Adobe `cmap-resources` (BSD 3-Clause License, https://github.com/adobe-type-tools/cmap-resources) via `hayro-cmap` (MIT / Apache-2.0 License, https://github.com/LaurenzV/hayro).

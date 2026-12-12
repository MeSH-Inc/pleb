# Third-Party Notices

`pleb` is distributed under the MIT License (see `LICENSE`). Prebuilt release archives and source builds incorporate or derive from the following third-party components:

## 1. wick (`wickproject/wick`)

- Upstream: https://github.com/wickproject/wick
- License: MIT License
- Copyright (c) 2026 Pseudo Anonymous, Inc.

## 2. Chromium Cronet (`libcronet.a` / `libcronet.so` via `SagerNet/cronet-go`)

Prebuilt Cronet release archives link Chromium 154.0.8037.49 Cronet binaries built from `SagerNet/cronet-go` (commit `2767273ce7ab`, https://github.com/SagerNet/cronet-go).

Chromium is distributed under the BSD 3-Clause License:

```text
Copyright 2015 The Chromium Authors. All rights reserved.

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

   * Redistributions of source code must retain the above copyright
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

## 3. Rust Crate Dependencies

Direct and transitive Rust crates compiled into `pleb` are pinned in `Cargo.lock` and distributed under permissive licenses (MIT, Apache-2.0, BSD-2-Clause, BSD-3-Clause, ISC, Zlib, Unicode-3.0).

## 4. Mozilla Public Suffix List (`data/public_suffix_list.txt.gz`)

`pleb` embeds a compressed snapshot of the Mozilla Public Suffix List (https://publicsuffix.org/) for offline cookie domain and RFC 6265bis `SameSite` evaluation. The Public Suffix List is distributed under the Mozilla Public License, v. 2.0 (https://mozilla.org/MPL/2.0/).

## 5. Optional Chromium Embedded Framework (CEF)

Prebuilt `pleb` archives do NOT bundle CEF binaries. Users who opt into installing the local CEF `v6-meta` renderer via `share/pleb/scripts/install-cef-mac.sh` or `share/pleb/scripts/install-cef-linux.sh` download official CEF minimal distributions (BSD 3-Clause License, https://github.com/chromiumembedded/cef) directly from Spotify's CEF CDN.

## 6. Embedded PDF CJK CMaps (`data/pdf_cmaps.bin.gz`)

`pleb` embeds a gzip-compressed binary snapshot of the 65 predefined Adobe CJK PDF CMap resources derived from Adobe `cmap-resources` (BSD 3-Clause License, https://github.com/adobe-type-tools/cmap-resources) via `hayro-cmap` (MIT / Apache-2.0 License, https://github.com/LaurenzV/hayro).

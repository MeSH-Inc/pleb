# Calendar module and path crate comparison

## Question

For the [W2 foundation study](73-architecture-and-qualification.md), what protection does a separate compilation unit add to a narrow module, and what does it cost to build the same CLI?

The experiment starts from `a6f2b0ae7987811daeeee80ba68e6927549b8409` after the MCP and disclosure dependency changes. [Calendar](../src/calendar.rs) has eight public functions, no dependency outside the standard library and callers in twelve production modules. The only direct `pleb::calendar` import outside the library is an HTTP cache integration test. Existing re-exports in search and page cache stay in place.

Both variants hide `pleb::calendar` and expose the HTTP-date parser through `pleb::http_evidence::parse_http_date_unix`. The same integration test uses that narrower entry point in each variant.

* **Module** keeps the calendar implementation in the library with crate visibility.
* **Crate** moves the identical implementation into a private, dependency-free `pleb-calendar` path package. The library imports it under the same internal name. The package is a default workspace member so ordinary library test discovery reaches it. Its Rust source stays inside the build identity scan and the scan also includes its manifest.

These changes exist only in temporary exports. The checks use local inputs and the default Rust transport. Each clean build uses a fresh target outside the checkout, the same locked registry graph, two Cargo jobs and no compiler cache. A lockfile comparison permits only the added local package and one direct dependency on it. Both variants activated the same 134 combinations of registry package, version and features across normal and build dependencies.

## What the compiler enforced

Both variants passed the two calendar unit tests, the multi-hop cache custody test, the production dependency gate and the deterministic schema check. CLI help, schema and MCP snapshots matched the pinned revision. For each negative probe, the script requires the specified reason for rejection.

| Probe in a disposable copy | Module | Crate |
| --- | --- | --- |
| A second binary in the same package calls `pleb::calendar::calendar_date` | Private path, E0603 | Private path, E0603 |
| The same binary calls `pleb_calendar::calendar_date` directly | No such crate, E0433 | Compiles |
| Calendar calls `crate::fetch::sha256_hex` | Compiles, then the DAG test rejects the reverse edge | Cannot resolve `fetch`, E0433 |
| Add a dependency on `pleb` to the calendar manifest | No separate manifest | Cargo rejects the package cycle before compilation |

The split gives the leaf a stronger dependency boundary. It also gives every binary in the parent package access to the direct dependency. Restricting the library re-export cannot prevent that access. A design that requires the binary to use only a designated method would also need a separate package for the binary or an explicit import check covering direct dependency names.

## Distribution and test discovery

The module produced a 548-file archive with `cargo package --offline --locked --no-verify -p pleb`. Cargo rejected the split variant with exit 101 because the path dependency had no version requirement. Cargo removes the local path when preparing the package for a registry. A registry release with this design would need a resolvable versioned dependency or a separately verified way to assemble one package. This check skipped the archive verification build and published nothing.

Default workspace membership kept the calendar tests discoverable with `cargo test --lib`. A command limited to `-p pleb` would select only the parent package. Any adoption should account for package filters and retain the build identity coverage of both the leaf and its manifest.

## Reproduction

The [study script](../scripts/studies/foundation.py) uses Python 3.12 or later, the pinned Git object, locally cached Rust dependencies, the guarded Mac Cargo launcher and external storage at `/Volumes/rabbitx10/build/pleb-workers`. It creates private temporary state, disables home CEF and Keychain access, emits JSON lines and removes its own temporary directories. It never cleans a shared target. The reproducer yields for five seconds before each guarded job so other builds can take the slot.

```sh
python3 -I scripts/studies/foundation.py check
python3 -I scripts/studies/foundation.py measure
```

The build order is module then crate for pair 1, crate then module for pair 2. Each arm has four steps.

1. Build the default `pleb` binary in the empty development profile.
2. Change the calendar hour bound from `hour > 23` to the equivalent `hour >= 24` and rebuild.
3. Keep the calendar edit, add an explicit `u64` annotation to the retry-delay calculation in search, and rebuild.
4. Restore both inputs and build the empty release profile with the existing fat LTO, size optimization and one codegen unit.

Cargo's JSON artifact stream records which targets actually rebuild. The harness rejects unexpected registry recompiles during incremental runs, skipped local rebuilds and a rebuilt split leaf after the consumer edit. The daemon build fingerprint still tracks production source changes in both arms.

Read the individual pairs separately. The two orders expose sensitivity to which variant ran first. They cannot establish a stable performance ranking. A faster build cannot compensate for a lost compiler boundary, a missing test or a broken distribution path.

## Measurement conditions

Apple M4 Pro, 24 GiB memory, macOS 26.7.4 arm64, deployment target 14.0, rustc 1.99.1 and Cargo 1.99.1. Both host and resource guards admit the command before `/usr/bin/time -lp` starts. The timer includes the standard Cargo and storage wrappers. The JSON field `outside_timer_s` covers voluntary pauses, admission, queueing and supervisor overhead. Maximum RSS is the largest process high-water mark reported by macOS for the timed command tree. It does not sum the memory of simultaneous processes. System file caches, other host activity and thermal state can vary between runs.

## Observations

| Pair | Build | Module s | Crate s | Module MiB | Crate MiB |
| --- | --- | ---: | ---: | ---: | ---: |
| 1 | Clean dev | 45.21 | 38.26 | 2,056.0 | 2,042.8 |
| 1 | Calendar edit | 6.19 | 10.56 | 1,638.7 | 1,667.5 |
| 1 | Caller edit | 6.17 | 14.07 | 1,619.9 | 1,620.2 |
| 1 | Clean release | 152.65 | 144.63 | 3,183.3 | 3,183.0 |
| 2 | Clean dev | 38.10 | 39.34 | 2,054.9 | 2,044.0 |
| 2 | Calendar edit | 8.41 | 9.77 | 1,638.4 | 1,668.1 |
| 2 | Caller edit | 5.72 | 7.77 | 1,619.1 | 1,619.9 |
| 2 | Clean release | 142.57 | 141.71 | 3,181.4 | 3,183.5 |

The clean development ranking changed when the order reversed. Both incremental edits took longer in the split build in both pairs. Cargo reused the calendar package after the caller edit, but the parent library and binary still rebuilt. The split caller edit ranged from 7.77 to 14.07 seconds, so a single timing would give a misleading estimate of the cost.

The split release built 8.02 seconds faster in pair 1 and 0.86 seconds faster in pair 2. All four stripped release binaries occupied 13,266,176 bytes each, with peak RSS spanning 3,181.4–3,183.5 MiB. The size observation says nothing about byte identity. Each clean development build compiled 152 registry artifacts, each clean release compiled 154, and no incremental build recompiled a registry artifact.

## Recommendation

Prefer a private module and narrow entry points for this leaf under the current single-package distribution model. Keep the reverse-edge test. The path crate adds real compiler enforcement in the upward direction. Revisit it if that boundary warrants a versioned package or verified packaging change, with a separate check for what the binary itself may import. The observations cover this calendar leaf on one host. Larger foundations and extraction workloads remain open questions.

### Production decision

The library now keeps the module private. The cache integration test uses the independently computed receipt time `784111740` for 6 November 1994 at 08:49 UTC. The expected expiry 90 seconds later is independent of the HTTP date parser under test. This also removes the need for the experimental parser re-export. The search and page-cache interfaces in the comparison remain available. A compile-fail test guards the direct import path.

#!/usr/bin/env python3
"""Generate a deterministic SPDX 2.3 JSON SBOM for pleb from Cargo metadata and data/native-deps.json."""

import argparse
import datetime as dt
import json
import pathlib
import subprocess
import sys


def cargo_metadata(repo_root: pathlib.Path) -> dict:
    raw = subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked"],
        cwd=repo_root,
        text=True,
    )
    for line in raw.splitlines():
        if line.startswith('{"packages":'):
            return json.loads(line)
    return json.loads(raw)


def spdx_id(prefix: str, name: str, version: str) -> str:
    safe = "".join(c if c.isalnum() or c in "-." else "-" for c in f"{prefix}-{name}-{version}")
    return f"SPDXRef-{safe}"


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate SPDX 2.3 JSON SBOM for pleb.")
    parser.add_argument("--output", required=True, help="Output SPDX JSON file path")
    parser.add_argument("--repo-root", default=".", help="Repository root directory")
    args = parser.parse_args()

    repo_root = pathlib.Path(args.repo_root).resolve()
    meta = cargo_metadata(repo_root)
    native_deps = json.loads((repo_root / "data/native-deps.json").read_text())

    root_pkg = next(p for p in meta["packages"] if p["name"] == "pleb")
    pleb_ver = root_pkg["version"]
    root_spdx = spdx_id("Package", "pleb", pleb_ver)

    packages = [
        {
            "SPDXID": root_spdx,
            "name": "pleb",
            "versionInfo": pleb_ver,
            "downloadLocation": "https://github.com/MeSH-Inc/pleb",
            "filesAnalyzed": False,
            "licenseConcluded": root_pkg.get("license") or "MIT",
            "licenseDeclared": root_pkg.get("license") or "MIT",
            "supplier": "Organization: Memory Sync Hub LLC",
        }
    ]
    relationships = [
        {
            "spdxElementId": "SPDXRef-DOCUMENT",
            "relationshipType": "DESCRIBES",
            "relatedSpdxElement": root_spdx,
        }
    ]

    deps = [p for p in meta["packages"] if p["name"] != "pleb"]
    deps.sort(key=lambda p: (p["name"].lower(), p["version"]))
    seen_ids = {root_spdx}
    for pkg in deps:
        pid = spdx_id("Crate", pkg["name"], pkg["version"])
        if pid in seen_ids:
            continue
        seen_ids.add(pid)
        lic = pkg.get("license") or "NOASSERTION"
        packages.append(
            {
                "SPDXID": pid,
                "name": pkg["name"],
                "versionInfo": pkg["version"],
                "downloadLocation": pkg.get("repository") or "https://crates.io/crates/" + pkg["name"],
                "filesAnalyzed": False,
                "licenseConcluded": lic,
                "licenseDeclared": lic,
                "externalRefs": [
                    {
                        "referenceCategory": "PACKAGE-MANAGER",
                        "referenceType": "purl",
                        "referenceLocator": f"pkg:cargo/{pkg['name']}@{pkg['version']}",
                    }
                ],
            }
        )
        relationships.append(
            {
                "spdxElementId": root_spdx,
                "relationshipType": "DEPENDS_ON",
                "relatedSpdxElement": pid,
            }
        )

    # Native Cronet & embedded data snapshots from data/native-deps.json
    cronet = native_deps["cronet"]
    for plat, art in sorted(cronet["artifacts"].items()):
        cid = spdx_id("Native-Cronet", plat, cronet["chromium_version"])
        packages.append(
            {
                "SPDXID": cid,
                "name": f"chromium-cronet-{plat}",
                "versionInfo": cronet["chromium_version"],
                "downloadLocation": f"{cronet['mirror_base_url']}/{art['mirror_asset']}",
                "filesAnalyzed": False,
                "licenseConcluded": cronet["license"],
                "licenseDeclared": cronet["license"],
                "checksums": [{"algorithm": "SHA256", "checksumValue": art["sha256"]}],
            }
        )
        relationships.append(
            {
                "spdxElementId": root_spdx,
                "relationshipType": "OPTIONAL_DEPENDENCY_OF",
                "relatedSpdxElement": cid,
            }
        )

    for name, ver, url, lic in [
        ("mozilla-public-suffix-list", "embedded", "https://publicsuffix.org/", "MPL-2.0"),
        ("adobe-cmap-resources", "embedded", "https://github.com/adobe-type-tools/cmap-resources", "BSD-3-Clause"),
    ]:
        eid = spdx_id("Embedded", name, ver)
        packages.append(
            {
                "SPDXID": eid,
                "name": name,
                "versionInfo": ver,
                "downloadLocation": url,
                "filesAnalyzed": False,
                "licenseConcluded": lic,
                "licenseDeclared": lic,
            }
        )
        relationships.append(
            {
                "spdxElementId": root_spdx,
                "relationshipType": "CONTAINS",
                "relatedSpdxElement": eid,
            }
        )

    doc = {
        "spdxVersion": "SPDX-2.3",
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": f"pleb-{pleb_ver}",
        "documentNamespace": f"https://github.com/MeSH-Inc/pleb/spdx/pleb-{pleb_ver}",
        "creationInfo": {
            "created": dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
            "creators": ["Organization: Memory Sync Hub LLC", "Tool: pleb-generate-sbom"],
        },
        "packages": packages,
        "relationships": relationships,
    }

    out_path = pathlib.Path(args.output)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(doc, indent=2) + "\n")
    print(f"Wrote SPDX 2.3 SBOM ({len(packages)} packages) to {out_path}")
    return 0


if __name__ == "__main__":
    sys.exit(main())

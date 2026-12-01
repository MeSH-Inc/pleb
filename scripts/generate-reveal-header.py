#!/usr/bin/env python3
"""Encode the canonical reveal script as adjacent C string literals."""

import argparse
import json
from pathlib import Path


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("input_js", type=Path)
    parser.add_argument("output_header", type=Path)
    args = parser.parse_args()

    # Read bytes before decoding to preserve line endings and the final newline.
    script = args.input_js.read_bytes().decode("utf-8")
    literals = [
        json.dumps(line, ensure_ascii=False) for line in script.splitlines(keepends=True)
    ] or ['""']
    header = "\n".join(
        ["#pragma once", "", "static const char PLEB_REVEAL_SCRIPT_JS[] =", *literals, ";", ""]
    )
    args.output_header.write_bytes(header.encode("utf-8"))


if __name__ == "__main__":
    main()

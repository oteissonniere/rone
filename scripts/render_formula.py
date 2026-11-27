#!/usr/bin/env python3
"""Renders homebrew/rone.rb.tpl into a formula.

Usage: render_formula.py <version> <arm_sha256> <x86_sha256> [bottle.json ...]

Without bottle JSONs the formula has no bottle block. With them it gets a top-level
`bottle do` block (root_url + one aligned `sha256 <tag>: "<digest>"` line per
bottle tag) matching the images pushed to ghcr.io/oteissonniere/rone.
"""
import json
import re
import sys


def main():
    version, arm_sha, x86_sha = sys.argv[1:4]
    template = open("homebrew/rone.rb.tpl", encoding="utf-8").read()

    tags = []
    for path in sys.argv[4:]:
        with open(path, encoding="utf-8") as f:
            _, formula = next(iter(json.load(f).items()))
        tags.extend((tag, tag_data["sha256"]) for tag, tag_data in formula["bottle"]["tags"].items())

    if tags:
        tags = sorted(tags)
        max_tag = max(len(tag) for tag, _ in tags)
        lines = ["  bottle do", '    root_url "https://ghcr.io/v2/oteissonniere/rone"']
        lines += [
            f'    sha256 {tag}:{" " * (max_tag - len(tag) + 1)}"{sha}"'
            for tag, sha in tags
        ]
        lines.append("  end")
        block = "\n".join(lines) + "\n"
    else:
        block = None

    template = (
        template
        .replace("__VERSION__", version)
        .replace("__SHA256_ARM__", arm_sha)
        .replace("__SHA256_X86__", x86_sha)
    )
    if block is None:
        output = re.sub(r"^__BOTTLE_BLOCK__$\n", "", template, flags=re.M)
    else:
        output = template.replace("__BOTTLE_BLOCK__", block)
    sys.stdout.write(output)


if __name__ == "__main__":
    main()

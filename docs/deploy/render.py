#!/usr/bin/env python3
"""Writes the files that deploy-prod-bore.md is made of, with real values for its placeholders.

  render.py --values deploy-prod-bore.private.md --out DIR

A file is a block of code whose first line is `# app/...` (the folder of the compose) or `# /etc/...`
(written under DIR/root). The values are the lines NAME=value of the --values file; a variable of the
environment with the same name wins, so that secrets need not be written anywhere:

  BORE_SECRET=... BORE_ADMIN_TOKEN=... FAST_LINK_AUTH=... render.py ...

Exit 1 if a placeholder has no value: it is left as it is in the files, and its name is printed.
"""

import argparse
import os
import pathlib
import re
import sys

GUIDE = pathlib.Path(__file__).with_name("deploy-prod-bore.md")
PLACEHOLDER = re.compile(r"<([A-Z][A-Z0-9_]+)>")


def files(guide):
    """(path, content) of each block that is a file."""
    for block in re.findall(r"^```\w+\n(.*?)^```$", guide, re.S | re.M):
        first, _, rest = block.partition("\n")
        path = re.fullmatch(r"# (app/\S+|/etc/\S+)", first)
        if path:
            yield path[1], rest


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--values", type=pathlib.Path, help="file with the lines NAME=value")
    parser.add_argument("--out", type=pathlib.Path, required=True, help="new or empty folder")
    args = parser.parse_args()
    if args.out.exists() and any(args.out.iterdir()):
        sys.exit(f"{args.out} is not empty")

    values = {}
    if args.values:
        lines = args.values.read_text(encoding="utf-8")
        values = dict(re.findall(r"^([A-Z][A-Z0-9_]+)=(\S.*)$", lines, re.M))
    missing = set()

    def value(match):
        name = match[1]
        found = os.environ.get(name) or values.get(name)
        if not found:
            missing.add(name)
        return found or match[0]

    # The compose has secrets in it: nobody else may read what is written here.
    os.umask(0o077)
    for path, content in files(GUIDE.read_text(encoding="utf-8")):
        path = PLACEHOLDER.sub(value, path)
        file = args.out / ("root" + path if path.startswith("/") else path)
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(PLACEHOLDER.sub(value, content), encoding="utf-8")
        print(file)
    if missing:
        sys.exit("no value for: " + ", ".join(sorted(missing)))


if __name__ == "__main__":
    main()

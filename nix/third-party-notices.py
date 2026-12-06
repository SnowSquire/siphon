#!/usr/bin/env python3
"""Generate THIRD-PARTY-NOTICES.txt from a cargo vendor directory.

The notices file has to ship with the executables: MIT and BSD require the
copyright and permission notices to accompany every copy, Apache-2.0 requires
the license and any NOTICE, and MPL-2.0 requires telling the recipient where the
source can be obtained. `cargo about` cannot do this job offline and comes with
no license texts of its own, so this walks the vendored crates instead:

* every crate gets one line in the index: name, version, the license expression
  it declares, its copyright line and its repository;
* each license text is printed once, taken from a crate that actually ships it
  (crates that omit the file fall back to the text another crate of the same
  license ships, minus that crate's copyright line);
* the ported (non-crate) code is a fixed list at the bottom of this file.

The output is deterministic: crates are sorted by name then version, and texts
by license id then content hash.
"""

from __future__ import annotations

import argparse
import glob
import hashlib
import os
import re
import sys
import tomllib

# Licenses we are willing to pick when an expression offers a choice, best
# first. Anything not named here stops the build: a new dependency under an
# unfamiliar license should be a decision, not a silent entry.
PREFERENCE = [
    "MIT",
    "MIT-0",
    "Apache-2.0",
    "BSD-3-Clause",
    "BSD-2-Clause",
    "ISC",
    "Zlib",
    "0BSD",
    "BSL-1.0",
    "Unicode-3.0",
    "Unlicense",
    "CDLA-Permissive-2.0",
    "MPL-2.0",
]

RANK = {name: i for i, name in enumerate(PREFERENCE)}
UNKNOWN_RANK = 50

# SPDX exceptions are short addenda to the base license. The only one in the
# tree is LLVM's, and no crate ships it as a separate file.
EXCEPTION_TEXTS = {
    "LLVM-exception": """\
---- LLVM Exceptions to the Apache 2.0 License ----

As an exception, if, as a result of your compiling your source code, portions
of this Software are embedded into an Object form, you may redistribute such
embedded code in an Object form without a requirement to comply with the
conditions of Sections 4(a), 4(b) and 4(d) of the License.

In addition, if you combine or link compiled forms of this Software with
software that is licensed under the GPLv2 ("Combined Software") and if a court
of competent jurisdiction determines that the patent provision (Section 3), the
indemnity provision (Section 9) or other Section of the License conflicts with
the conditions of the GPLv2, you may retroactively and prospectively choose to
deem waived or otherwise exclude such Section(s) of the License, but only in
their entirety and only with respect to the Combined Software.
"""
}

# Canonical texts for licenses that a vendored crate declares but ships no file
# for. A real file is always preferred; these only keep a permissive license
# from failing the build when the crate's own LICENSE is a different one.
FALLBACK_TEXTS = {
    "MIT-0": """\
MIT No Attribution

Permission is hereby granted, free of charge, to any person obtaining a copy of
this software and associated documentation files (the "Software"), to deal in
the Software without restriction, including without limitation the rights to
use, copy, modify, merge, publish, distribute, sublicense, and/or sell copies of
the Software, and to permit persons to whom the Software is furnished to do so.

THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY, FITNESS
FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE AUTHORS OR
COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER
IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN
CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
""",
}

# Code that came from another project rather than from crates.io. Kept here
# because it is not in the vendor tree, so no scan can find it.
PORTED = [
    {
        "name": "Media Common",
        "url": "https://github.com/bluenviron/mediacommon",
        "license": "MIT",
        "copyright": "Copyright (c) 2023 aler9",
        "where": "crates/daemon/src/media (MPEG-TS demux, H.264, AAC)",
    },
    {
        "name": "gortsplib",
        "url": "https://github.com/bluenviron/gortsplib",
        "license": "MIT",
        "copyright": "Copyright (c) 2020 aler9",
        "where": "crates/daemon/src/media (H.264 and MPEG4-GENERIC packetization)",
    },
    {
        "name": "twitch-dlp",
        "url": "https://github.com/DmitryScaletta/twitch-dlp",
        "license": "MIT",
        "copyright": "Copyright (c) DmitryScaletta",
        "where": "crates/daemon/src/media/dvr.rs (DVR playlist discovery)",
    },
]

LICENSE_FILE = re.compile(r"^(LICEN[CS]E|COPYING|COPYRIGHT|UNLICENSE)", re.IGNORECASE)
NOTICE_FILE = re.compile(r"^NOTICE", re.IGNORECASE)
COPYRIGHT_LINE = re.compile(r"(?i)^\s*(copyright|\(c\)|©).*?\d{4}")
TOKEN = re.compile(r"\s*(\(|\)|[A-Za-z0-9.+\-:]+)")

# Filename fragments that name a license. Used before content sniffing.
FILENAME_HINTS = {
    "MIT": ("MIT",),
    "MIT-0": ("MIT0", "MIT-0"),
    "Apache-2.0": ("APACHE",),
    "MPL-2.0": ("MPL",),
    "BSD-3-Clause": ("BSD3", "BSD-3"),
    "BSD-2-Clause": ("BSD2", "BSD-2"),
    "ISC": ("ISC",),
    "Zlib": ("ZLIB",),
    "0BSD": ("0BSD",),
    "BSL-1.0": ("BOOST", "BSL"),
    "Unicode-3.0": ("UNICODE",),
    "Unlicense": ("UNLICENSE",),
}

# Content probes for files whose name does not say which license it is.
SNIFF = [
    ("Apache-2.0", "Apache License"),
    ("MPL-2.0", "Mozilla Public License"),
    ("BSL-1.0", "Boost Software License"),
    ("Unicode-3.0", "UNICODE LICENSE"),
    ("CC0-1.0", "CC0 1.0 Universal"),
    ("Unlicense", "This is free and unencumbered software"),
    ("ISC", "ISC License"),
    ("Zlib", "zlib License"),
    ("BSD-3-Clause", "Neither the name of"),
    ("MIT", "Permission is hereby granted, free of charge"),
]


class ManifestError(Exception):
    """A crate manifest or license expression this script cannot handle."""


def tokenize(expression: str) -> list[str]:
    # `MIT/Apache-2.0` is the old crates.io spelling of `MIT OR Apache-2.0`.
    expression = re.sub(r"\s*/\s*", " OR ", expression)
    tokens, position = [], 0
    while position < len(expression):
        match = TOKEN.match(expression, position)
        if not match:
            raise ManifestError(f"cannot parse license expression {expression!r}")
        tokens.append(match.group(1))
        position = match.end()
    return tokens


def parse(expression: str):
    tokens = tokenize(expression)
    position = 0

    def peek() -> str | None:
        return tokens[position] if position < len(tokens) else None

    def take() -> str:
        nonlocal position
        token = tokens[position]
        position += 1
        return token

    def term():
        token = peek()
        if token == "(":
            take()
            node = disjunction()
            if peek() != ")":
                raise ManifestError(f"unbalanced parentheses in {expression!r}")
            take()
        elif token is None:
            raise ManifestError(f"empty license expression {expression!r}")
        else:
            node = ("id", take())
        if peek() == "WITH":
            take()
            node = ("with", node, take())
        return node

    def conjunction():
        node = term()
        while peek() == "AND":
            take()
            node = ("and", [node, term()])
        return node

    def disjunction():
        node = conjunction()
        while peek() == "OR":
            take()
            node = ("or", [node, conjunction()])
        return node

    return disjunction()


def alternatives(node) -> list[frozenset[str]]:
    """The expression in disjunctive normal form: a list of license sets."""
    kind = node[0]
    if kind == "id":
        return [frozenset([node[1]])]
    if kind == "with":
        base = node[1]
        if base[0] != "id":
            raise ManifestError(f"exception on a compound expression: {node!r}")
        return [frozenset([base[1], node[2]])]
    if kind == "and":
        combined = [frozenset()]
        for child in node[1]:
            combined = [left | right for left in combined for right in alternatives(child)]
        return combined
    if kind == "or":
        return [alt for child in node[1] for alt in alternatives(child)]
    raise ManifestError(f"unknown node {node!r}")


def rank(identifier: str) -> int:
    if identifier in EXCEPTION_TEXTS:
        return 0
    # An unusable branch only has to cost more than every real one; whether it
    # is acceptable is checked after a branch is chosen.
    return RANK.get(identifier, UNKNOWN_RANK)


def choose(expression: str) -> list[str]:
    """The licenses this distribution relies on: one branch of each OR, all of AND."""
    options = alternatives(parse(expression))
    best = min(options, key=lambda alt: (sum(rank(i) for i in alt), sorted(alt)))
    for identifier in best:
        if identifier not in RANK and identifier not in EXCEPTION_TEXTS:
            raise ManifestError(
                f"no preference for license {identifier!r}; add it to PREFERENCE (and ship its text)"
            )
    return sorted(best)


def read_manifest(path: str) -> dict:
    with open(path, "rb") as handle:
        return tomllib.load(handle)


def crate_dirs(vendor: str):
    for manifest in sorted(glob.glob(os.path.join(vendor, "*", "*", "Cargo.toml"))):
        directory = os.path.dirname(manifest)
        package = read_manifest(manifest).get("package")
        if package is None:
            continue
        yield directory, package


def text_files(directory: str, pattern: re.Pattern) -> list[str]:
    entries = sorted(os.listdir(directory))
    return [
        os.path.join(directory, name)
        for name in entries
        if pattern.search(name) and os.path.isfile(os.path.join(directory, name))
    ]


def read(path: str) -> str:
    with open(path, encoding="utf-8", errors="replace") as handle:
        return handle.read()


def sniff(path: str) -> str | None:
    return sniff_text(read(path))


def sniff_text(text: str) -> str | None:
    for identifier, needle in SNIFF:
        if needle in text:
            return identifier
    return None


def grants_license(text: str, identifier: str) -> bool:
    """Whether a lone file is the license itself rather than a pointer to it."""
    probe = sniff_text(text)
    if probe is not None and probe != identifier:
        return False
    # `LICENSE` files that only say "licensed under X, see LICENSE-X" name the
    # license without granting anything; using one would attribute the wrong
    # text to the crate.
    return len(text) > 600


def pick_file(files: list[str], identifier: str, sole: bool) -> str | None:
    for hint in FILENAME_HINTS.get(identifier, ()):
        for path in files:
            if hint.lower() in os.path.basename(path).lower():
                return path
    for path in files:
        if sniff(path) == identifier:
            return path
    # A lone file belongs to a lone license. A crate that is dual-licensed and
    # ships one file has only licensed one of the two, so the other text comes
    # from the generic copy rather than from the wrong file.
    if sole and len(files) == 1 and grants_license(read(files[0]), identifier):
        return files[0]
    return None


def strip_copyright(text: str) -> str:
    lines = [line for line in text.splitlines() if not COPYRIGHT_LINE.match(line)]
    while lines and not lines[0].strip():
        lines.pop(0)
    return "\n".join(lines).strip("\n") + "\n"


def normalize_body(text: str) -> str:
    """The license text without its copyright lines, whitespace-normalised.

    The copyright lines live in the index, attached to the crate that declares
    them, so keying the text on them would print one block per crate. Without
    them each license is one block, which is all the license asks for.
    """
    lines = [line.rstrip() for line in strip_copyright(text).splitlines()]
    out: list[str] = []
    blank = False
    for line in lines:
        if line:
            out.append(line)
            blank = False
        elif out and not blank:
            out.append("")
            blank = True
    while out and not out[-1]:
        out.pop()
    return "\n".join(out) + "\n"


def copyright_lines(files: list[str]) -> list[str]:
    found: list[str] = []
    for path in files:
        for line in read(path).splitlines():
            if COPYRIGHT_LINE.match(line):
                line = line.strip()
                if line not in found:
                    found.append(line)
        if found:
            break
    return found


def sha(text: str) -> str:
    return hashlib.sha256(text.encode()).hexdigest()[:16]


def collect(vendor: str):
    crates = []
    for directory, package in crate_dirs(vendor):
        name = package.get("name")
        version = package.get("version")
        expression = package.get("license")
        if not name or not version:
            continue
        if not isinstance(expression, str) or not expression.strip():
            expression = package.get("license-file") and "LicenseRef-custom" or ""
        if not expression:
            raise ManifestError(f"{directory}: no license and no license-file")
        licenses = choose(expression)

        files = text_files(directory, LICENSE_FILE)
        texts = {}
        sole = len([i for i in licenses if i not in EXCEPTION_TEXTS]) == 1
        for identifier in licenses:
            if identifier in EXCEPTION_TEXTS:
                continue
            path = pick_file(files, identifier, sole)
            if path is not None:
                texts[identifier] = read(path)
        crates.append(
            {
                "name": name,
                "version": version,
                "expression": expression,
                "licenses": licenses,
                "texts": texts,
                "copyright": copyright_lines(files),
                "authors": package.get("authors") or [],
                "repository": package.get("repository") or "",
                "notices": [read(path) for path in text_files(directory, NOTICE_FILE)],
            }
        )
    return crates


def generic_texts(crates) -> dict[str, str]:
    """A copyright-free copy of each license, for crates that ship no file."""
    generic: dict[str, str] = {}
    wanted = {
        identifier
        for crate in crates
        for identifier in crate["licenses"]
        if identifier not in crate["texts"] and identifier not in EXCEPTION_TEXTS
    }
    for identifier in sorted(wanted):
        for crate in crates:
            if crate["licenses"] == [identifier] and identifier in crate["texts"]:
                generic[identifier] = strip_copyright(crate["texts"][identifier])
                break
        else:
            if identifier in FALLBACK_TEXTS:
                generic[identifier] = FALLBACK_TEXTS[identifier]
                continue
            raise ManifestError(
                f"no vendored crate ships the text of {identifier}; add it to FALLBACK_TEXTS or the repo"
            )
    return generic


def render(crates, generic, version: str) -> str:
    out: list[str] = []
    add = out.append
    add("THIRD-PARTY NOTICES")
    add("====================")
    add("")
    add(f"Siphon {version} is distributed under MIT OR Apache-2.0; see LICENSE-MIT")
    add("and LICENSE-APACHE. This file lists every crate vendored for the build,")
    add("with its license text once, and the code ported from other projects. It is")
    add("generated from the same sources the binaries were built from, so it cannot")
    add("drift from them.")
    add("")

    add("Code ported from other projects")
    add("-------------------------------")
    for entry in PORTED:
        add(f"{entry['name']} <{entry['url']}>")
        add(f"  {entry['license']} — {entry['copyright']}")
        add(f"  used in {entry['where']}")
    add("")

    add("Rust crates")
    add("-----------")
    add("name version | declared license | copyright")
    for crate in sorted(crates, key=lambda c: (c["name"].lower(), c["version"])):
        copyright = "; ".join(crate["copyright"]) or "; ".join(crate["authors"]) or "—"
        add(f"{crate['name']} {crate['version']} | {crate['expression']} | {copyright}")
    add("")

    # MPL-2.0 is the one license here that asks for something beyond the notice:
    # the recipient has to be told where the covered source can be obtained.
    mpl = [crate for crate in crates if "MPL-2.0" in crate["licenses"]]
    if mpl:
        add("MPL-2.0 source availability")
        add("---------------------------")
        add("MPL-2.0 §3.2: the source of these crates is available at the URL, or")
        add("from crates.io under the same name and version.")
        add("")
        for crate in sorted(mpl, key=lambda c: (c["name"].lower(), c["version"])):
            source = (
                crate["repository"]
                or f"https://crates.io/crates/{crate['name']}/{crate['version']}"
            )
            add(f"{crate['name']} {crate['version']} — {source}")
        add("")

    add("License texts")
    add("-------------")
    add("Each license appears once: the same grant does not need to be reprinted")
    add("per crate, and variants differ only in title or appendix. The copyright")
    add("line that has to travel with it is on the crate's line above, which is the")
    add("attribution MIT, BSD, ISC, Zlib, BSL and Unicode require; 0BSD and the")
    add("Unlicense require none at all.")
    add("")
    for identifier in [name for name in PREFERENCE if name not in EXCEPTION_TEXTS]:
        body = generic.get(identifier)
        if body is None:
            for crate in crates:
                if identifier in crate["licenses"] and identifier in crate["texts"]:
                    body = normalize_body(crate["texts"][identifier])
                    break
        if body is None:
            continue
        add(f"--- {identifier} ---")
        add("")
        add(body.rstrip())
        add("")
    for identifier in sorted(EXCEPTION_TEXTS):
        add(f"--- {identifier} ---")
        add("")
        add(EXCEPTION_TEXTS[identifier].strip())
        add("")

    notices: dict[str, tuple[str, list[str]]] = {}
    for crate in sorted(crates, key=lambda c: (c["name"].lower(), c["version"])):
        for text in crate["notices"]:
            key = sha(normalize_body(text))
            entry = notices.setdefault(key, (text, []))
            entry[1].append(f"{crate['name']} {crate['version']}")
    if notices:
        add("NOTICE files")
        add("------------")
        add("Apache-2.0 requires these to travel with the work; identical files are")
        add("printed once.")
        add("")
        for key in sorted(notices):
            text, applies = notices[key]
            crates_word = "crate" if len(applies) == 1 else "crates"
            add(f"--- NOTICE ({len(applies)} {crates_word}) ---")
            add("")
            add(text.rstrip())
            add("")

    return "\n".join(out).rstrip() + "\n"


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--vendor", required=True, help="crane vendor directory")
    parser.add_argument("--output", required=True, help="file to write")
    parser.add_argument("--version", default="", help="Siphon version for the header")
    parser.add_argument(
        "--check",
        action="store_true",
        help="only verify that every license can be resolved",
    )
    args = parser.parse_args(argv)

    try:
        crates = collect(args.vendor)
        generic = generic_texts(crates)
    except ManifestError as error:
        print(f"third-party-notices: {error}", file=sys.stderr)
        return 1

    if args.check:
        return 0

    document = render(crates, generic, args.version)
    with open(args.output, "w", encoding="utf-8") as handle:
        handle.write(document)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))

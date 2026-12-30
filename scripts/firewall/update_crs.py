#!/usr/bin/env python3
"""Take the attack patterns of the WAF from the OWASP Core Rule Set (CRS).

Writes, from the latest release of the CRS or from a copy of it:

  src/firewall/waf/crs.rs                  the patterns
  tests/fixtures/firewall/crs-tests.json   the CRS's own tests of them

  update_crs.py                  download the latest release
  update_crs.py --version 4.32.0 download that one
  update_crs.py --crs DIR        use an unpacked copy
  update_crs.py --check          change nothing, fail when something would change

AWS does not publish its patterns: the tables below say which ones of the CRS
stand for which AWS rule. What is left out or changed has its reason next to it.
A change that no longer applies, or a choice that no longer finds anything, is
an error: someone has to look at what the CRS did.
"""

import argparse
import io
import json
import pathlib
import re
import sys
import tarfile
import tempfile
import urllib.parse
import urllib.request

import yaml

REPO = pathlib.Path(__file__).resolve().parents[2]
CODE = REPO / "src/firewall/waf/crs.rs"
TESTS = REPO / "tests/fixtures/firewall/crs-tests.json"
RELEASES = "https://api.github.com/repos/coreruleset/coreruleset/releases/latest"
ARCHIVE = "https://github.com/coreruleset/coreruleset/archive/refs/tags/v{}.tar.gz"

# ─── The choices ─────────────────────────────────────────────────────────────

# CRS rule -> what it looks for (`Family` in catalog.rs). Paranoia level 1, plus
# 944260, which is the published attack of CVE-2022-22965.
#
# Not here, of the ones that would fit:
#   931110, 931120  remote files by host name: the AWS rule is about addresses
#   941310          markup in US-ASCII, an encoding no browser accepts any more;
#                   its bytes are part of ordinary UTF-8 letters
#   944110          "runtime" with "java." anywhere: every Java error report
REGEXES = {
    913100: "BadBot",
    930100: "LocalFile",
    930110: "LocalFile",
    933140: "LocalFile",
    941110: "Xss",
    941130: "Xss",
    941140: "Xss",
    941160: "Xss",
    941170: "Xss",
    941190: "Xss",
    941200: "Xss",
    941210: "Xss",
    941220: "Xss",
    941230: "Xss",
    941240: "Xss",
    941250: "Xss",
    941260: "Xss",
    941270: "Xss",
    941280: "Xss",
    941290: "Xss",
    941300: "Xss",
    941350: "Xss",
    941360: "Xss",
    941370: "Xss",
    941390: "Xss",
    941400: "Xss",
    944100: "JavaRce",
    944120: "JavaRce",
    944150: "Log4j",
    944260: "JavaRce",
}

# CRS rule -> (what, by). The CRS leaves false positives to whoever tunes it;
# here a rule must be fit to block as it is.
CHANGES = {
    941130: [
        # Pictures and documents travel in JSON as `data:image/png;base64,...`.
        ("|;base64)", ")"),
        # `application/xhtml+xml` is in the Accept header of every browser.
        ("x(?:link:href|html|mlns)", "x(?:link:href|mlns)"),
        # `pattern = ...` is in many configuration files.
        (r"|pattern[\s\x0b]*=", ""),
    ],
    941160: [
        # ` src=1.2.3.4` is how firewalls write their logs, ` style=` is prose;
        # what these attributes can run is found by `javascript:`.
        ("(?:background|formaction|lowsrc|on(", "(?:formaction|on("),
        ("|zoom)|ping|s(?:rc|tyle))[", "|zoom))["),
    ],
    941170: [
        # "JavaScript: The Good Parts": a sentence has a space there.
        (r"javascript:(?:.+[\(\.<=\[\x5c]|", r"javascript:[^\s\x0b](?:.*[\(\.<=\[\x5c]|"),
        # As above, `data:` counts only for what a browser would run.
        (
            r"data:(?:(?:[a-z][0-9A-Z_a-z]+/[0-9A-Z_a-z][\+\-0-9A-Z_a-z]+[0-9A-Z_a-z])?[,;]|",
            r"data:(?:(?:text/(?:html|xml|x?-?(?:java|ecma)script)|image/svg\+xml|"
            r"application/(?:xhtml\+xml|xml|x?-?(?:java|ecma)script))?[,;]|",
        ),
        # What is left of it, without reaching across a whole text: `data:` is
        # also the first word of many YAML files.
        (
            r".*?(?:;.*?\b(?:base64|charset=)|,.*?<.*?[0-9A-Z_a-z].*?>)",
            r"[^,\n]{0,64},[^\n]*?<[^\n]*?[0-9A-Z_a-z][^\n]*?>",
        ),
    ],
    # "JavaScript: The Good Parts", again.
    941210: [("colon;)).", r"colon;))[^\s\x0b]")],
    941220: [("colon;)).", r"colon;))[^\s\x0b]")],
    # "(see this) ... [1]", "in the document [1]".
    941370: [(r"[\s\x0b]*(?:/\*|[\)\[])", r"(?:[\s\x0b]*/\*|\)?\[)")],
    # "Please confirm (or not)", `import {a} from "b"`.
    941390: [(r"[\s\x0b]*[\(\{]", r"\(")],
    # "[link] ... then apply the patch ... and call `this`".
    941400: [
        (r"[^\.]*\.).*(?:", r"[\s\x0b]*\.)(?:[\s\x0b]|/\*.*?\*/)*(?:"),
        (r"[^\.]*\..*call", r"[\s\x0b]*\.[\s\x0b]*call"),
    ],
    # `java.lang.RuntimeException` is in every Java error report.
    944100: [("(?:runtime|processbuilder)", r"(?:runtime|processbuilder)\b")],
    944120: [
        ("(?:runtime|processbuilder)", r"\b(?:runtime|processbuilder)\b"),
        # So is `System.getProperty`, next to the name of the runtime.
        ("(?:prototype(?:clone|serialization)factor|getpropert)y",
         "prototype(?:clone|serialization)factory"),
    ],
}

# Looked for in every header, not only where the CRS does.
IN_EVERY_HEADER = {941160}

# Names that honest sites serve, or that clients ask for on their own.
HONEST_PATHS = [
    # Folders of a machine, not of a site: `proc/1` is part of honest paths.
    r"(proc|sys)/(?!self).*",
    r"/(proc|sys)/",
    # What web applications read when they start.
    r"config([._-](dev|prod|sample|test))?\.(json|xml|txt|toml|ya?ml)",
    # A project, not its secrets: every page that shows its files has them.
    r"\.(git(attributes|ignore|keep|modules)|(ai|cursor|docker|eslint|hg|svn)ignore)",
    r"\.(eslintrc|jshintrc|bowerrc|prettierrc|editorconfig|yarnrc(\.yml)?|bunfig\.toml)",
    r"\.(travis\.ya?ml|gitlab-ci\.yml|coveralls\.yml|coverage|rubocop\.yml|php_cs\.dist)",
    r"\.?phpcs\.xml(\.dist)?",
    r"\.terraform\.lock\.hcl",
    r"/(package(-lock|s)?|npm-shrinkwrap|composer)\.json",
    r"/(gruntfile\.js|webpack\.config\.js|yarn\.lock|composer\.lock)",
    r"bower\.json|vercel\.json|netlify\.toml|remix\.config\.js|bitbucket-pipelines\.yml",
    r"cargo\.toml|pyproject\.toml|pytest\.ini|go\.(mod|sum)|setup\.py|build\.zig\.zon",
    r"Dockerfile|Chart\.yaml|kustomization\.yml|coverage\.xml",
    # File managers ask for them by themselves.
    r"/?\.DS_Store|Thumbs\.db|Desktop\.ini",
    # Development servers (Vite, Storybook) serve their modules there.
    r"/@(fs|id)/|node_modules/\.cache/",
    # The names of an API and of an administration page.
    r"/auth\.json|openvpn/|perl/(lib|bin)",
]

# Files of a system that an attacker asks for first. The whole list has every
# file under /etc, which any page about Linux has too.
SYSTEM_FILES = [
    r"etc/(passwd|shadow|gshadow|group|sudoers)",
    r"proc/(self|version|cmdline)",
    r"(boot|win)\.ini|windows/system32|system32/config|winnt/repair",
    r"\.(ssh|aws)/|\.bash_|WEB-INF/|wp-config\.",
]

# Names that only an attack puts in a request. The whole list has classes like
# java.lang.String, which every Java error report is full of.
JAVA_CLASSES = [
    r"OgnlContext|OgnlUtil|com\.opensymphony\.xwork2|javassist|PropertyUtilsBean",
    r"javax\.naming\.InitialContext|javax\.script\.ScriptEngineManager",
    r"java\.beans\.XMLDecode",
]

# CRS rule -> (family, words to take or None for all, words to leave out).
WORDS = {
    930120: ("LocalFile", SYSTEM_FILES, []),
    930130: ("ExploitablePath", None, HONEST_PATHS),
    930140: ("ExploitablePath", None, []),
    # The digits that are not digits: `http://⓪ⓧⓐ⑨ⓕⓔⓐ⑨ⓕⓔ`. Other notations of an
    # address are read by code (urls.rs), names are below.
    934110: ("CloudMetadata", [r".*[^\x00-\x7f].*"], []),
    # The start of a CDATA section is in every other XML document.
    941180: ("Xss", None, [r"<!\[cdata\["]),
    944130: ("JavaRce", JAVA_CLASSES, []),
}

# What the words above do not have, or have only with something around it.
MORE_WORDS = {
    # The services that give a cloud machine its credentials.
    "CloudMetadata": [
        "169.254.169.254",
        "169.254.170.2",
        "100.100.100.200",
        "192.0.0.192",
        "fd00:ec2::254",
        "metadata.google.internal",
        "metadata.packet.net",
        "//metadata/",
        "//instance-data/",
        "//rancher-metadata/",
    ],
    # CVE-2022-22965 with other properties than the published ones,
    # CVE-2022-22963, and how the examples of AWS go on.
    "JavaRce": [
        "class.module.classloader",
        "class.classloader",
        "spring.cloud.function.routing-expression",
        ".getruntime(",
        "freemarker.template.utility.",
    ],
}

# Extensions that are not refused:
#   com                       `/users/someone@example.com`
#   sh                        installers, made to be downloaded
#   cer crt xsd               certificates and schemas are public
#   dll dat                   WebAssembly applications load them
#   ws                        WebSocket addresses
#   back copy lock save swap  verbs of an API, `/document.save`
HONEST_EXTENSIONS = set("com sh cer crt xsd dll dat ws back copy lock save swap".split())

# ─── Reading the CRS ─────────────────────────────────────────────────────────


def fail(why):
    sys.exit(f"update_crs.py: {why}")


def download(version):
    if version is None:
        with urllib.request.urlopen(RELEASES, timeout=60) as answer:
            version = json.load(answer)["tag_name"].removeprefix("v")
    with urllib.request.urlopen(ARCHIVE.format(version), timeout=300) as answer:
        archive = answer.read()
    target = tempfile.mkdtemp(prefix="crs-")
    with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
        tar.extractall(target, filter="data")
    return next(pathlib.Path(target).iterdir())


class Crs:
    def __init__(self, root):
        self.root = root
        self.rules = {}
        files = sorted((root / "rules").glob("REQUEST-9*.conf"))
        if not files:
            fail(f"{root} is not a copy of the CRS")
        for file in files:
            self.read(file.read_text())
        setup = (root / "rules/REQUEST-901-INITIALIZATION.conf").read_text()
        version = re.search(r"OWASP CRS ver\.(\d+\.\d+\.\d+)", setup)
        self.version = version[1] if version else fail("the CRS does not say its version")
        found = re.search(r"tx\.restricted_extensions=([^'%]+)'", setup)
        self.extensions = [e.strip("./") for e in (found[1] if found else "").split()]

    def read(self, text):
        rule, chained = None, False
        for line in re.sub(r"\\\n\s*", "", text).splitlines():
            found = re.match(
                r'\s*SecRule\s+(\S+|"[^"]*")\s+"((?:[^"\\]|\\.)*)"(?:\s+"(.*)")?', line
            )
            if not found:
                continue
            variables, operator, actions = found[1].strip('"'), found[2], found[3] or ""
            number = re.search(r"\bid:(\d+)", actions)
            if number:
                rule = self.rules[int(number[1])] = {"variables": variables, "operators": []}
            elif not chained:
                fail(f"a rule without a number: {line[:100]}")
            rule["operators"].append(operator.replace('\\"', '"'))
            chained = re.search(r"(^|,)chain(,|$)", actions) is not None

    def rule(self, number):
        return self.rules.get(number) or fail(f"the CRS has no rule {number} any more")

    def patterns(self, number):
        """The regexes of a rule: all of them must match."""
        found = []
        for operator in self.rule(number)["operators"]:
            if not operator.startswith("@rx "):
                fail(f"{number} is not made of regexes: {operator[:60]}")
            found.append(operator[4:])
        for what, by in CHANGES.get(number, []):
            hits = [i for i, pattern in enumerate(found) if what in pattern]
            if len(hits) != 1 or found[hits[0]].count(what) != 1:
                fail(f"{number} does not have {what!r} once: look at what changed in it")
            found[hits[0]] = found[hits[0]].replace(what, by)
        for pattern in found:
            # Set operations of the `regex` crate that PCRE does not have.
            if re.search(r"\[[^\]]*(&&|--|~~)", pattern):
                fail(f"{number} would mean something else to the regex crate")
        return found

    def words(self, number):
        operator = self.rule(number)["operators"][0]
        if operator.startswith("@pm "):
            words = operator[4:].split()
        elif operator.startswith("@pmFromFile "):
            lines = (self.root / "rules" / operator.split()[1]).read_text().splitlines()
            words = [line.strip() for line in lines]
            words = [word for word in words if word and not word.startswith("#")]
        else:
            fail(f"{number} is not made of words: {operator[:60]}")
        return words

    def headers(self, number):
        """In which headers a rule looks."""
        if number in IN_EVERY_HEADER:
            return "Every"
        variables = self.rule(number)["variables"].split("|")
        if "REQUEST_HEADERS" in variables:
            return "Every"
        agent = "REQUEST_HEADERS:User-Agent" in variables
        if agent and "REQUEST_HEADERS:Referer" in variables:
            return "AgentAndReferer"
        return "Agent" if agent else "None"


def chosen(crs, number):
    """The words of a rule that are used, and those that are not."""
    family, take, leave = WORDS[number]
    words = crs.words(number)

    def in_any(word, patterns):
        return any(re.fullmatch(pattern, word, re.IGNORECASE) for pattern in patterns)

    for pattern in (take or []) + leave:
        if not any(re.fullmatch(pattern, word, re.IGNORECASE) for word in words):
            fail(f"nothing in {number} is {pattern!r} any more")
    used = [w for w in words if (take is None or in_any(w, take)) and not in_any(w, leave)]
    return family, used, [word for word in words if word not in used]


def shaped(family, words):
    """Ready to be searched for: lowercase, none inside another."""
    ready = set()
    for word in words:
        word = word.lower()
        # The name of a hidden file or of a folder starts after a slash:
        # `/user/repo.git/` is not `.git/`. `.sql.gz` is the end of a name.
        starts = word.startswith(".") and not word.startswith(".sql.")
        if family == "ExploitablePath" and (starts or word.endswith("/")):
            word = "/" + word.lstrip("/")
        ready.add(word)
    return sorted(w for w in ready if not any(o != w and o in w for o in ready))


# ─── Writing ─────────────────────────────────────────────────────────────────


def quoted(text):
    if '"' not in text and "\\" not in text:
        return f'"{text}"'
    hashes = "#" * (max((len(m) for m in re.findall(r'(?<=")#*', text)), default=-1) + 1)
    return f'r{hashes}"{text}"{hashes}'


def code(crs):
    lines = [
        "//! Attack patterns of the OWASP CRS " + crs.version + ".",
        "//!",
        "//! Written by `scripts/firewall/update_crs.py`, which also says which ones were",
        "//! left out or changed, and why. Do not edit.",
        "//!",
        "//! OWASP CRS is Copyright (c) 2006-2020 Trustwave and contributors, Copyright (c)",
        "//! 2021-2026 CRS project, under the Apache License 2.0: `licenses/OWASP-CRS.txt`.",
        "",
        "use super::catalog::Family;",
        "use super::engine::{Headers, Pattern, Words};",
        "",
        f'pub(crate) const VERSION: &str = "{crs.version}";',
        "",
        "pub(super) static PATTERNS: &[Pattern] = &[",
    ]
    for number, family in REGEXES.items():
        lines += [
            "    Pattern {",
            f"        id: {number},",
            f"        family: Family::{family},",
            f"        headers: Headers::{crs.headers(number)},",
            "        all: &[",
            *(f"            {quoted(pattern)}," for pattern in crs.patterns(number)),
            "        ],",
            "    },",
        ]
    lines += ["];", "", "pub(super) static WORDS: &[Words] = &["]
    groups = []
    for number in WORDS:
        family, used, _ = chosen(crs, number)
        groups.append((number, family, crs.headers(number), used))
    for family, words in MORE_WORDS.items():
        groups.append((0, family, "Every", words))
    for number, family, headers, words in groups:
        lines += [
            "    Words {",
            f"        id: {number},",
            f"        family: Family::{family},",
            f"        headers: Headers::{headers},",
            "        any: &[",
            *(f"            {quoted(word)}," for word in shaped(family, words)),
            "        ],",
            "    },",
        ]
    extensions = {extension.lower() for extension in crs.extensions}
    if not HONEST_EXTENSIONS <= extensions:
        fail(f"not in the CRS any more: {HONEST_EXTENSIONS - extensions}")
    lines += [
        "];",
        "",
        "/// In order.",
        "pub(super) static EXTENSIONS: &[&str] = &[",
        *(f'    "{extension}",' for extension in sorted(extensions - HONEST_EXTENSIONS)),
        "];",
        "",
    ]
    return "\n".join(lines)


def tests(crs):
    """The tests of the rules that are used. Rules whose words are only partly
    used keep the tests about those."""
    cases = []
    for number in [*REGEXES, *WORDS, 920440]:
        dropped = []
        if number in WORDS:
            family, used, _ = chosen(crs, number)
            dropped = shaped(family, used)
        file = next((crs.root / "tests/regression/tests").glob(f"*/{number}.yaml"), None)
        if file is None:
            fail(f"{number} has no tests")
        for test in yaml.safe_load(file.read_text())["tests"]:
            stage = test["stages"][0]
            request, log = stage["input"], stage["output"]["log"]
            hit = number in log.get("expect_ids", [])
            if not hit and number not in log.get("no_expect_ids", []):
                continue
            headers = [
                [name, str(value)]
                for name, value in request["headers"].items()
                # The same in every test.
                if name not in ("Host", "Accept") and value != "OWASP CRS test agent"
            ]
            data = request.get("data", "") or ""
            if dropped and hit:
                text = " ".join([request["uri"], data, *(value for _, value in headers)])
                text += urllib.parse.unquote_plus(text)
                if not any(word.lstrip("/") in text.lower() for word in dropped):
                    continue
            case = {"rule": number, "test": test["test_id"], "hit": hit}
            case |= {"method": request["method"], "uri": request["uri"]}
            if headers:
                case["headers"] = headers
            if data:
                case["data"] = data
            cases.append(json.dumps(case, ensure_ascii=False))
    return "[\n" + ",\n".join(cases) + "\n]\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--crs", type=pathlib.Path, help="an unpacked copy of the CRS")
    parser.add_argument("--version", help="the release to download, the latest if missing")
    parser.add_argument("--check", action="store_true", help="only compare")
    arguments = parser.parse_args()
    crs = Crs(arguments.crs or download(arguments.version))
    changed = False
    for path, content in [(CODE, code(crs)), (TESTS, tests(crs))]:
        same = path.exists() and path.read_text() == content
        changed |= not same
        if not same and not arguments.check:
            path.write_text(content)
        state = "as it was" if same else "different" if arguments.check else "written"
        print(f"{path.relative_to(REPO)}: {state} (CRS {crs.version})")
    if changed and arguments.check:
        sys.exit(1)


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
"""Compare the rules of the WAF with the ones that AWS documents today.

  check_aws_rules.py          fail when something is different
  check_aws_rules.py --write  save what AWS says; then the tests of
                              src/firewall/waf/catalog.rs say what to change there

Compared are names, groups and default actions, saved in
tests/fixtures/firewall/aws-rules.json. AWS does not publish the patterns: those
are from the OWASP CRS, see update_crs.py.
"""

import argparse
import json
import pathlib
import re
import sys
import urllib.request

REPO = pathlib.Path(__file__).resolve().parents[2]
SAVED = REPO / "tests/fixtures/firewall/aws-rules.json"
PAGE = "https://docs.aws.amazon.com/waf/latest/developerguide/aws-managed-rule-groups-{}.md"

# Group in our files -> (page, name of AWS). In the order they are applied.
GROUPS = {
    "ip-reputation": ("ip-rep", "AWSManagedRulesAmazonIpReputationList"),
    "core": ("baseline", "AWSManagedRulesCommonRuleSet"),
    "known-bad-inputs": ("baseline", "AWSManagedRulesKnownBadInputsRuleSet"),
}


def rules_of(page, group):
    """The rows of the table that follows the name of the group."""
    start = page.find(f"Name: `{group}`")
    if start < 0:
        sys.exit(f"{group} is not in the documentation any more, or not in the same way")
    section = re.split(r"^## ", page[start:], maxsplit=1, flags=re.M)[0]
    rows = re.findall(r"^\|\s*([\w\\]+)\s*\|(.*)\|\s*$", section, flags=re.M)
    for name, about in rows:
        action = re.search(r"Rule action: (\w+)", about)
        if action:
            yield name.replace("\\", ""), action[1]


def documented():
    pages = {}
    for page, _ in GROUPS.values():
        if page not in pages:
            with urllib.request.urlopen(PAGE.format(page), timeout=60) as answer:
                pages[page] = answer.read().decode()
    rules = []
    for name, (page, group) in GROUPS.items():
        found = [{"set": name, "name": rule, "action": action} for rule, action in rules_of(pages[page], group)]
        if not found:
            sys.exit(f"no rule found in {group}: the documentation has changed shape")
        rules += found
    return rules


def main():
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--write", action="store_true", help="save what AWS says")
    write = parser.parse_args().write
    now, saved = documented(), json.loads(SAVED.read_text())
    text = {json.dumps(rule): f"{rule['set']} {rule['name']} {rule['action']}" for rule in now + saved}
    now, saved = ([json.dumps(rule) for rule in rules] for rules in (now, saved))
    for rule in saved:
        if rule not in now:
            print(f"- {text[rule]}")
    for rule in now:
        if rule not in saved:
            print(f"+ {text[rule]}")
    if set(now) == set(saved):
        print(f"{len(now)} rules, as AWS documents them")
    elif write:
        SAVED.write_text(json.dumps([json.loads(rule) for rule in now], indent=1) + "\n")
        print(f"written: {SAVED.relative_to(REPO)}")
    else:
        sys.exit("the rules of AWS have changed")


if __name__ == "__main__":
    main()

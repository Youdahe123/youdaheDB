#!/usr/bin/env python3
"""Checks that npm and PyPI serve a released version, with the same files (#214).

usage: check_registries.py <version> <dir with the released SDK files>

A registry that isn't switched on is skipped, and so is a pre-release, which
is never published to one. Environment, set by the release workflow:
  NPM, PYPI                empty when that registry is off
  NPM_RESULT, PYPI_RESULT  how its publish job ended; if not "success", one
                           look instead of waiting for it to appear
  ATTEMPTS, DELAY          30 looks, 30 seconds apart: both registries sit
                           behind caches that can be 5 to 10 minutes old
  NPM_URL, PYPI_URL        other servers, for the tests
"""
import base64
import hashlib
import json
import os
import re
import sys
import time
import urllib.request

PACKAGE = "youdahedb"


class NotYet(Exception):
    """Not served; may still be on its way."""


class Wrong(Exception):
    """Served, but not what was released. Waiting won't fix it."""


def fetch(url, accept):
    req = urllib.request.Request(url, headers={"Accept": accept, "User-Agent": "release-check"})
    try:
        with urllib.request.urlopen(req, timeout=20) as res:
            body = json.load(res)
    except (OSError, ValueError) as e:  # HTTP errors, timeouts, not JSON
        raise NotYet(f"{url}: {e}")
    if not isinstance(body, dict):
        raise NotYet(f"{url}: unexpected response")
    return body


def digest(path, algorithm):
    with open(path, "rb") as f:
        return hashlib.new(algorithm, f.read())


def number(version):
    return tuple(int(n) for n in version.split("."))


def check_npm(version, files):
    base = os.environ.get("NPM_URL", "https://registry.npmjs.org")
    # the document `npm install` reads
    doc = fetch(f"{base}/{PACKAGE}", "application/vnd.npm.install-v1+json")
    latest = doc.get("dist-tags", {}).get("latest", "none")
    served = doc.get("versions", {}).get(version)
    if not served:
        raise NotYet(f"{version} isn't there, latest is {latest}")
    path = os.path.join(files, f"{PACKAGE}-{version}.tgz")
    want = "sha512-" + base64.b64encode(digest(path, "sha512").digest()).decode()
    if served.get("dist", {}).get("integrity") != want:
        raise Wrong(f"{version} isn't the released {os.path.basename(path)}")
    # a newer latest is fine: this may be a re-run of an old release
    if not re.fullmatch(r"\d+\.\d+\.\d+", latest) or number(latest) < number(version):
        raise NotYet(f"{version} is there, but `npm install` still gets {latest}")


def check_pypi(version, files):
    base = os.environ.get("PYPI_URL", "https://pypi.org")
    # the index pip reads
    doc = fetch(f"{base}/simple/{PACKAGE}/", "application/vnd.pypi.simple.v1+json")
    served = {f["filename"]: f["hashes"].get("sha256") for f in doc.get("files", [])}
    for name in (f"{PACKAGE}-{version}-py3-none-any.whl", f"{PACKAGE}-{version}.tar.gz"):
        if name not in served:
            raise NotYet(f"{name} isn't there")
        if served[name] != digest(os.path.join(files, name), "sha256").hexdigest():
            raise Wrong(f"{name} isn't the released file")


def main(version, files):
    if "-" in version:
        print(f"::notice::{version} is a pre-release: never published to npm or PyPI, nothing to check")
        return 0
    number(version)  # a malformed version is a bug here, not a missing release

    waiting = {}
    for name, key, check in (("npm", "NPM", check_npm), ("PyPI", "PYPI", check_pypi)):
        if os.environ.get(key):
            result = os.environ.get(f"{key}_RESULT") or "success"
            waiting[name] = (check, result)
        else:
            print(f"::notice::{name} is switched off: not checked")

    attempts = int(os.environ.get("ATTEMPTS", "30"))
    delay = float(os.environ.get("DELAY", "30"))
    failed = False
    for attempt in range(1, attempts + 1):
        for name, (check, result) in list(waiting.items()):
            try:
                check(version, files)
                print(f"{name}: serves {version}, same files as the release")
            except NotYet as e:
                if attempt < attempts and result == "success":
                    print(f"{name}: attempt {attempt}/{attempts}: {e}", flush=True)
                    continue
                why = "" if result == "success" else f" (its publish job: {result})"
                print(f"::error::{name} doesn't serve {version}{why}: {e}. See docs/RELEASING.md")
                failed = True
            except Wrong as e:
                print(f"::error::{name}: {e}")
                failed = True
            del waiting[name]
        if not waiting:
            break
        time.sleep(delay)
    return 1 if failed else 0


if __name__ == "__main__":
    if len(sys.argv) != 3:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1], sys.argv[2]))

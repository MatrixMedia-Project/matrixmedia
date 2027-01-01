#!/usr/bin/env python3
"""Which checks does a change need?

Every check of a pull request asks this first and leaves its work out only if the answer is a
clear no. The rules:

  - A check runs when the change touches its part, or a part that its own part uses. For Rust,
    Cargo.toml files say who uses whom; tests that read files of another part are found in the code.
  - A file this script does not know needs every check. So does a change of the script itself.
  - Only pull requests into development leave anything out. After a merge, for a release and by
    hand everything runs. After a merge deploy-stage.yml builds the images.
  - Whoever asks must treat every exit code but 10 as yes: a broken script leaves nothing out.

  ci_plan.py needs CHECK          exit code 10: not needed. 0: needed.
  ci_plan.py rust-tests GROUP     the arguments of cargo test for this machine, or nothing
  ci_plan.py show                 the whole plan as a table (Markdown)
  ci_plan.py why FILE...          what these files need
  ci_plan.py image-parts COMMIT   which programs differ from an all-in-one image of that commit

  --base REV    compare with this commit instead of asking GitHub's environment
"""
import functools
import json
import os
import pathlib
import re
import subprocess
import sys

# False: the plan only says what it would leave out, and everything runs. That is the way back
# if a check is ever left out that would have failed.
LEAVE_OUT = True

ROOT = pathlib.Path(__file__).resolve().parent.parent
NOT_NEEDED = 10

RUST_IMAGES = ("mm-core", "mm-media-worker", "mm-caption-worker", "mm-live-engine")
IMAGES = RUST_IMAGES + ("mm-switch", "mm-web", "mm-fakestripe")
CHECKS = ("cargo-test", "rust-s3", "spec-gen", "go-test", "web-test", "fresh-clone", "stream") + tuple(f"image:{i}" for i in IMAGES)
RUST = "rust:"  # rust:<folder of a crate> stands for a touched crate, rust:* for all
TEST = "test:"  # test:<name> stands for one integration test
OWN = "own:"    # own:<folder of a crate> stands for all integration tests of that crate, not of its users
EVERYTHING = frozenset(CHECKS) | {RUST + "*"}

# The first match counts. What the rows give is what the file needs by itself; the Rust crates
# that use a touched one, and tests that read the file, are added afterwards.
RULES = [
    # How the checks themselves work.
    (r"scripts/(ci_plan|test_ci_plan)\.py|scripts/ci-(test-times\.json|apt-get\.sh|own-db\.sh)", EVERYTHING),
    (r"\.github/(workflows/(test|build-images|fresh-clone)\.yml|actions/.*)", EVERYTHING),
    # Tested in the job that shows the plan, which always runs
    (r"scripts/((test_)?development_state|test_ci_apt_get)\.py|\.github/workflows/development-state\.yml", set()),
    # Rust
    (r"Cargo\.(toml|lock)", {RUST + "*", "image:mm-core", "image:mm-fakestripe"}),
    (r"rust-toolchain\.toml", {RUST + "*"}),
    (r"crates/([^/]+)/.*\.md", set()),
    (r"crates/[^/]+/tests/([^/]+)(\.rs|/main\.rs)", {TEST + r"\1"}),
    (r"crates/([^/]+)/tests/.*", {OWN + r"\1"}),
    (r"crates/([^/]+)/.*", {RUST + r"\1"}),
    (r"mm-core/data/.*", {"stream"}),
    # The media server
    (r"services/mm-switch/.*\.md", set()),
    (r"services/mm-switch/.*", {"go-test", "stream", "image:mm-switch"}),
    # Web
    (r"web/(package(-lock)?|tsconfig\.base)\.json", {"web-test", "stream", "image:mm-web"}),
    (r"web/.*\.md", set()),
    (r"web/packages/(client|mm-viewer)/.*", {"web-test", "stream", "image:mm-web"}),
    (r"web/packages/.*", {"web-test", "image:mm-web"}),
    (r"web/.*", {"web-test"}),
    (r"contracts/api/.*", {"web-test", "spec-gen"}),
    (r"contracts/.*", {"web-test"}),
    # Images. Those of mm-switch and mm-web take a minute and are built with every change of
    # their part. The Rust images take 48 minutes together and only show what the tests cannot
    # when Cargo.lock or a Dockerfile changes; test_ci_plan.py looks after the files they get.
    (r"infra/docker/Dockerfile", {f"image:{i}" for i in RUST_IMAGES}),
    (r"infra/docker/Dockerfile\.web(\.dockerignore)?", {"image:mm-web"}),
    (r"infra/docker/Dockerfile\.fakestripe", {"image:mm-fakestripe"}),
    (r"\.dockerignore", {f"image:{i}" for i in RUST_IMAGES} | {"image:mm-fakestripe"}),
    # allinone-image.yml builds this one and plays a stream through it
    (r"infra/docker/(Dockerfile\.allinone(\.dockerignore)?|allinone/.*)", set()),
    (r"infra/docker/Dockerfile\.prebuilt", set()),
    # A fresh copy has to start
    (r"infra/docker/.*|justfile|\.nvmrc|scripts/dev\.sh|\.gitmodules|demo/.*", {"fresh-clone"}),
    (r"\.github/workflows/stream-changed\.yml", {"stream"}),
    # Has a workflow of its own, like all of deploy/, and a test of the viewer reads the proxy's rule
    (r"deploy/templates/.*", {"web-test"}),
    # Has a workflow of its own, with its own paths
    (r"\.github/.*|deploy/.*|infra/helm/.*|deny\.toml|\.cargo/audit\.toml|tools/stream-test/.*", set()),
    # Nothing runs or reads these in a check (what does is found in the code, see readers())
    (r".*\.md|docs/.*|LICENSE|llms\.txt|\.gitignore|Jenkinsfile", set()),
    (r"infra/(grafana|prometheus)/.*|terraform/.*|dist/.*|examples/.*|tools/.*", set()),
    (r"scripts/(bump-version|e2e-test|load-test|pg-backup|pg-restore)\.sh|scripts/test-client\.html", set()),
    # No check tests the SDKs for phones
    (r"sdks/.*", set()),
]

# Tests that look at whole folders without naming them in a way readers() finds, and at what.
LOOKS_AT = {
    "crates/mm-core/tests/settings_registry.rs": r"crates/[^/]+/src/.*\.rs",  # every direct env::var
    "crates/mm-api/tests/rest_contract_compat.rs": r"contracts/.*",
}


@functools.cache
def files():
    return subprocess.run(["git", "ls-files"], cwd=ROOT, capture_output=True, text=True, check=True).stdout.split("\n")[:-1]


@functools.cache
def crates():
    """name -> (folder, crates it uses, also only in tests). Read from the Cargo.toml files."""
    import tomllib
    found = {}
    for f in files():
        if re.fullmatch(r"crates/[^/]+/Cargo\.toml", f):
            t = tomllib.loads((ROOT / f).read_text())
            tables = [t] + list(t.get("target", {}).values())
            deps = {d for x in tables for k in ("dependencies", "dev-dependencies", "build-dependencies") for d in x.get(k, {})}
            found[t["package"]["name"]] = (f.rsplit("/", 1)[0], deps)
    return {n: (d, u & set(found)) for n, (d, u) in found.items()}


def crate_of(path):
    return next((n for n, (d, _) in crates().items() if path.startswith(d + "/")), None)


@functools.cache
def readers():
    """path or folder/ outside a crate -> who reads it: rust:<crate>, or test:<name> if only that
    integration test does, because then nobody who uses the crate is concerned."""
    out = {}
    for f in files():
        if not (f.startswith("crates/") and f.endswith(".rs")):
            continue
        crate, text = crate_of(f), (ROOT / f).read_text()
        m = re.fullmatch(r"crates/[^/]+/tests/([^/]+)\.rs", f)
        who = TEST + m[1] if m else RUST + f.split("/")[1]
        for name in set(re.findall(r'"/?((?:\.\./)+\w[^"\s]*)"', text)):
            for base in (pathlib.PurePosixPath(f).parent, pathlib.PurePosixPath(crates()[crate][0])):
                p = os.path.normpath(base / name)
                if p == "." or p.startswith(("..", crates()[crate][0] + "/")) or not (ROOT / p).exists():
                    continue
                out.setdefault(p + ("/" if (ROOT / p).is_dir() else ""), set()).add(who)
    return out


def needs_of(path):
    """What one changed file needs, before crates that use a touched one are added."""
    needs = None
    for pattern, what in RULES:
        if m := re.fullmatch(pattern, path):
            needs = {m.expand(w) if ":" in w and "\\" in w else w for w in what}
            break
    if needs is None:
        return set(EVERYTHING)
    for p, who in readers().items():
        if path == p or (p.endswith("/") and path.startswith(p)):
            needs |= who
    for test, looks_at in LOOKS_AT.items():
        if re.fullmatch(looks_at, path):
            needs.add(TEST + pathlib.PurePosixPath(test).stem)
    return needs


def touched_crates(needs):
    """The touched crates and all that use them."""
    folder = {d.split("/")[1]: n for n, (d, _) in crates().items()}
    names = {n[len(RUST):] for n in needs if n.startswith(RUST)}
    if "*" in names or names - set(folder):  # all, or a crate that is gone now
        return set(crates())
    hit = {folder[n] for n in names}
    while more := {n for n, (_, uses) in crates().items() if uses & hit} - hit:
        hit |= more
    return hit


def plan(changed):
    """check -> the changed files that make it necessary."""
    why = {}
    for f in changed:
        needs = needs_of(f)
        hit = touched_crates(needs) if any(n.startswith(RUST) for n in needs) else set()
        if any(n.startswith((TEST, OWN)) for n in needs):
            needs |= {"cargo-test"}
        if hit:
            needs |= {"cargo-test"}
            needs |= {"spec-gen"} if "mm-api" in hit else set()
            needs |= {"rust-s3"} if hit & {"mm-api", "mm-server"} else set()
            needs |= {"stream"} if hit & {"mm-server", "mm-fakestripe"} else set()
        for n in needs & set(CHECKS):
            why.setdefault(n, []).append(f)
    return why


def rust_tests(changed, group):
    """The integration tests of the touched crates for one of three machines, evenly by time."""
    needs = set().union(*(needs_of(f) for f in changed)) if changed is not None else EVERYTHING
    hit = touched_crates(needs) if any(n.startswith(RUST) for n in needs) else set()
    # The unit tests of all crates take a minute together and always go to the first machine; the
    # tests with the s3 feature go to the third.
    load = {1: 70.0, 2: 0.0, 3: 65.0}
    seconds = json.loads((ROOT / "scripts/ci-test-times.json").read_text())
    tests = []
    for f in files():
        m = re.fullmatch(r"(crates/[^/]+)/tests/([^/]+)(\.rs|/main\.rs)", f)
        if m and (crate_of(f) in hit or TEST + m[2] in needs or OWN + f.split("/")[1] in needs):
            tests.append((seconds.get(m[2], 2.0) + 0.5, m[2]))
    mine = []
    for time, name in sorted(tests, reverse=True):
        to = min(load, key=load.get)
        load[to] += time
        if to == group:
            mine.append(name)
    return sorted(set(mine))


def changed_files(base):
    """The changed files, or None when everything has to run."""
    if base:
        spec = [f"{base}...HEAD"]
    elif os.environ.get("GITHUB_EVENT_NAME") == "pull_request" and os.environ.get("GITHUB_BASE_REF") == "development":
        spec = ["HEAD^1", "HEAD"]  # GitHub checks out the merge of the pull request
    else:
        return None
    r = subprocess.run(["git", "diff", "--name-only", "--no-renames", *spec], cwd=ROOT, capture_output=True, text=True, check=True)
    return r.stdout.split("\n")[:-1]


# The programs in the all-in-one image that the stream test uses, and what they are built from.
IMAGE_PARTS = {
    "core": r"Cargo\.(toml|lock)|crates/[^/]+/(?!tests/).*|mm-core/data/.*",
    "switch": r"services/mm-switch/.*",
    "viewer": r"web/(package(-lock)?|tsconfig\.base)\.json|web/packages/(client|mm-viewer)/.*",
}


def image_parts(commit):
    """All of them when the commit is not known here."""
    r = subprocess.run(["git", "diff", "--name-only", "--no-renames", commit, "HEAD"], cwd=ROOT, capture_output=True, text=True)
    if r.returncode or not commit:
        return list(IMAGE_PARTS)
    changed = [f for f in r.stdout.split("\n") if f and not f.endswith(".md")]
    return [p for p, built_from in IMAGE_PARTS.items() if any(re.fullmatch(built_from, f) for f in changed)]


def few(names, n=3):
    return ", ".join(f"`{x}`" for x in names[:n]) + (f" and {len(names) - n} more" if len(names) > n else "")


def show(changed):
    if changed is None:
        return "Everything runs: this is not a pull request into development."
    why = plan(changed)
    rows = ["| Check | | Because of |", "| --- | --- | --- |"]
    for c in CHECKS:
        rows.append(f"| {c} | {'runs' if c in why else '**not needed**'} | {few(why[c]) if c in why else 'nothing it tests has changed'} |")
    head = f"{len(changed)} changed files need {len(why)} of {len(CHECKS)} checks."
    if not LEAVE_OUT:
        head += " **Trial: everything runs all the same.** The table says what will be left out later."
    return head + "\n\n" + "\n".join(rows)


def main(argv):
    base = None
    if "--base" in argv:
        i = argv.index("--base")
        base = argv[i + 1]
        del argv[i:i + 2]
    command, args = argv[0], argv[1:]
    if command == "why":
        for f in args:
            print(f"{f}: {', '.join(sorted(plan([f]))) or 'no check'}")
        return 0
    if command == "image-parts":
        print(" ".join(image_parts(args[0])))
        return 0
    changed = changed_files(base)
    if command == "show":
        print(show(changed))
        return 0
    if command == "rust-tests":
        # In the trial every test runs, only spread over the machines.
        names = rust_tests(changed if LEAVE_OUT else None, int(args[0]))
        print(" ".join(f"--test {n}" for n in names))
        return 0
    if command == "needs":
        check = args[0]
        if check not in CHECKS:
            raise SystemExit(f"no such check: {check}")
        why = None if changed is None else plan(changed)
        if why is None or check in why:
            print(f"{check} runs: " + ("everything runs here" if why is None else f"because of {few(why[check])}"))
            return 0
        title = "Not needed" if LEAVE_OUT else "Would not be needed"
        print(f"::notice title={title}: {check}::None of the {len(changed)} changed files concerns it.")
        return NOT_NEEDED if LEAVE_OUT else 0
    raise SystemExit(__doc__)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:] or ["help"]))

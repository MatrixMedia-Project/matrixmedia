#!/usr/bin/env python3
"""Tests of ci_plan.py, against this repository as it is."""
import os
import pathlib
import re
import subprocess
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import ci_plan as c

ALL = set(c.CHECKS)


def checks(*changed):
    return set(c.plan(changed))


class Plan(unittest.TestCase):
    def test_documents_need_nothing(self):
        self.assertEqual(checks("README.md", "docs/install.md", "CHANGELOG.md", "crates/mm-api/README.md"), set())

    def test_what_nobody_knows_needs_everything(self):
        for f in ("newpart/main.rs", "scripts/new.sh", "Makefile", "infra/new/x.yml"):
            self.assertEqual(checks("docs/install.md", f), ALL, f)

    def test_the_checks_themselves_need_everything(self):
        for f in ("scripts/ci_plan.py", ".github/workflows/test.yml", ".github/actions/needed/action.yml", "scripts/ci-apt-get.sh"):
            self.assertEqual(checks(f), ALL, f)

    def test_each_part_needs_its_own_tests_and_a_stream(self):
        self.assertEqual(checks("services/mm-switch/viewer.go"), {"go-test", "stream", "image:mm-switch"})
        self.assertEqual(checks("web/packages/mm-viewer/src/App.tsx"), {"web-test", "stream", "image:mm-web"})
        self.assertEqual(checks("web/packages/mm-dashboard/src/App.tsx"), {"web-test", "image:mm-web"})
        self.assertEqual(checks("web/landing-docs/index.html"), {"web-test"})
        self.assertEqual(checks("crates/mm-api/src/client.rs"), {"cargo-test", "rust-s3", "spec-gen", "stream"})

    def test_a_crate_brings_along_those_that_use_it(self):
        everyone = c.touched_crates({"rust:mm-core"})
        self.assertLessEqual({"mm-db", "mm-api", "mm-server", "mm-fleet-runner"}, everyone)
        self.assertEqual(c.touched_crates({"rust:mm-dns"}), {"mm-dns"})
        self.assertIn("stream", checks("crates/mm-payment/src/lib.rs"))
        self.assertEqual(checks("crates/mm-fleet-runner/src/main.rs"), {"cargo-test"})

    def test_a_crate_that_was_removed_needs_all_of_rust(self):
        self.assertEqual(c.touched_crates({"rust:mm-gone"}), set(c.crates()))

    def test_tests_that_read_files_of_other_parts(self):
        def tests(f):
            return {t for g in (1, 2, 3) for t in c.rust_tests([f], g)}
        self.assertIn("runner_role", tests("deploy/sql/mm_fleet_runner_role.sql"))
        self.assertIn("health", tests("infra/prometheus/matrixmedia-alerts.yml"))
        self.assertIn("sealed", tests("web/packages/mm-dashboard/src/pages/broadcast-servers/providers/fixtures/browser_sealed.json"))
        self.assertIn("plugin_contract", tests("contracts/plugin/v1/README.md"))
        self.assertIn("rest_contract_compat", tests("contracts/api/mm_api_v1.yaml"))
        # This one reads the source of every crate.
        self.assertIn("settings_registry", tests("crates/mm-dns/src/main.rs"))
        self.assertIn("stream", checks("mm-core/data/reserved_usernames.json"))

    def test_code_that_climbs_out_of_its_crate_is_known(self):
        """readers() finds paths that are written out. A test that goes up with parent(), or to
        the root of the repository, has to stand in LOOKS_AT."""
        climbs = set()
        for f in c.files():
            if f.startswith("crates/") and f.endswith(".rs"):
                text = (c.ROOT / f).read_text()
                if re.search(r'CARGO_MANIFEST_DIR"\)\s*\)\s*(\.parent\(\)|\.join\("(\.\./)*\.\."\)|\.ancestors)', text):
                    climbs.add(f)
        self.assertEqual(climbs, set(c.LOOKS_AT))

    def test_web_and_go_read_only_files_of_other_parts_that_bring_them_along(self):
        for part, check, kinds in (("web", "web-test", r"\.(ts|tsx|js|mjs|cjs|json|css|html)"), ("services/mm-switch", "go-test", r"\.go")):
            for f in c.files():
                if not (f.startswith(part + "/") and re.search(kinds + "$", f)):
                    continue
                for name in set(re.findall(r"""["'`( ]((?:\.\./)+\w[^"'`)\s]*)""", (c.ROOT / f).read_text(errors="replace"))):
                    p = os.path.normpath(os.path.join(os.path.dirname(f), name))
                    if not p.startswith(("..", part + "/")) and (c.ROOT / p).exists():
                        self.assertIn(check, checks(p + "/x" if (c.ROOT / p).is_dir() else p), f"{f} reads {p}")

    def test_an_image_is_built_when_its_dockerfile_changes(self):
        self.assertEqual(checks("infra/docker/Dockerfile.web"), {"image:mm-web"})
        self.assertEqual(checks("infra/docker/Dockerfile"), {f"image:{i}" for i in c.RUST_IMAGES})
        self.assertIn("image:mm-switch", checks("services/mm-switch/Dockerfile"))
        self.assertIn("image:mm-core", checks("Cargo.lock"))
        self.assertEqual(checks("infra/docker/Dockerfile.sygnal"), {"fresh-clone"})  # the dev stack builds it
        self.assertEqual(checks(".github/workflows/stream-changed.yml"), {"stream"})

    def test_the_programs_need_only_files_that_the_images_get(self):
        """The Rust images get only what .dockerignore lets through, and a change of the code
        does not build them. So a program must not include a file from anywhere else; the unit
        tests at the end of a source file may."""
        allowed = re.findall(r"(?m)^!(\S+)$", (c.ROOT / ".dockerignore").read_text())
        self.assertIn("crates", allowed)
        for f in c.files():
            if not re.fullmatch(r"crates/[^/]+/(src/.*|build)\.rs", f):
                continue
            program = (c.ROOT / f).read_text().split("#[cfg(test)]\nmod ")[0]
            crate = "/".join(f.split("/")[:2])
            for name in re.findall(r'include(?:_str|_bytes)?!\s*\([^;"]*(?:"CARGO_MANIFEST_DIR"[^;"]*)?"/?((?:\.\./)+\w[^"\s]*)"', program):
                for base in (f.rsplit("/", 1)[0], crate):
                    p = os.path.normpath(f"{base}/{name}")
                    if (c.ROOT / p).exists():
                        self.assertTrue(any(p == a or p.startswith(a + "/") for a in allowed), f"{f} includes {p}")

    def test_together_the_three_machines_run_every_integration_test_once(self):
        there = sorted(m[1] for f in c.files() if (m := re.fullmatch(r"crates/[^/]+/tests/([^/]+)(?:\.rs|/main\.rs)", f)))
        groups = [c.rust_tests(None, g) for g in (1, 2, 3)]
        self.assertEqual(sorted(sum(groups, [])), sorted(set(there)))
        self.assertEqual(len(there), len(set(there)), "two crates have a test of the same name: cargo --test runs both")
        self.assertTrue(all(groups))

    def test_only_a_pull_request_into_development_leaves_anything_out(self):
        old = dict(os.environ)
        try:
            for event, base in (("push", ""), ("pull_request", "main"), ("workflow_dispatch", ""), ("", "")):
                os.environ.update(GITHUB_EVENT_NAME=event, GITHUB_BASE_REF=base)
                self.assertIsNone(c.changed_files(None), (event, base))
        finally:
            os.environ.clear()
            os.environ.update(old)

    def test_the_parts_that_differ_from_a_ready_made_image(self):
        self.assertEqual(c.image_parts("HEAD"), [])
        self.assertEqual(c.image_parts("0123456789"), ["core", "switch", "viewer"])
        self.assertEqual(c.image_parts(""), ["core", "switch", "viewer"])

    def test_only_code_10_means_no(self):
        def ask(leave_out, check):
            c.LEAVE_OUT, old, c.changed_files, files = leave_out, c.LEAVE_OUT, lambda _: ["docs/install.md"], c.changed_files
            try:
                return c.main(["needs", check])
            finally:
                c.LEAVE_OUT, c.changed_files = old, files
        self.assertEqual(ask(True, "go-test"), c.NOT_NEEDED)
        self.assertEqual(ask(False, "go-test"), 0)
        self.assertRaises(SystemExit, ask, True, "no-such-check")
        action = (c.ROOT / ".github/actions/needed/action.yml").read_text()
        self.assertIn('if [ "$rc" -eq 10 ]; then', action)


class Workflows(unittest.TestCase):
    """The checks ask, and keep the names that the repository requires."""

    def test_every_check_asks(self):
        w = {n: (c.ROOT / f".github/workflows/{n}.yml").read_text() for n in ("test", "build-images", "fresh-clone", "stream-changed")}
        asked = set(re.findall(r"check: (\S+)", "\n".join(w.values())))
        self.assertEqual({x for x in c.CHECKS if not x.startswith("image:")} | {"image:${{"}, asked)

    def test_the_required_names_are_there(self):
        test = (c.ROOT / ".github/workflows/test.yml").read_text()
        for job in ("cargo-test", "spec-gen", "go-test", "web-test"):
            self.assertRegex(test, rf"(?m)^  {job}:$")
        self.assertIn("name: clone → stack up", (c.ROOT / ".github/workflows/fresh-clone.yml").read_text())
        images = (c.ROOT / ".github/workflows/build-images.yml").read_text()
        self.assertEqual(set(re.findall(r"- image: (\S+)", images)), set(c.IMAGES))

    def test_every_test_program_has_a_database_of_its_own(self):
        """Which programs run on a machine, and in which order, changes with every plan."""
        test = (c.ROOT / ".github/workflows/test.yml").read_text()
        self.assertIn("RUNNER=$GITHUB_WORKSPACE/scripts/ci-own-db.sh", test)
        self.assertEqual(set(re.findall(r"MM_DATABASE_URL: \S+/(\w+)$", test, re.M)), {"each_program_has_its_own"})
        self.assertTrue(os.access(c.ROOT / "scripts/ci-own-db.sh", os.X_OK))

    def test_a_job_that_waits_for_others_does_not_pass_when_they_did_not_run(self):
        """GitHub takes a skipped job for a good one, so the last one must always look."""
        test = (c.ROOT / ".github/workflows/test.yml").read_text()
        job = test[test.index("\n  cargo-test:\n"):]
        self.assertIn("if: always()", job[:600])
        self.assertIn("needs.rust.result", job[:900])


if __name__ == "__main__":
    unittest.main()

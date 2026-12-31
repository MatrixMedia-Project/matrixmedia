#!/usr/bin/env python3
"""Tests of development_state.py, with a made-up GitHub."""
import pathlib
import re
import sys
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import development_state as d

WORKFLOWS = pathlib.Path(__file__).resolve().parent.parent / ".github/workflows"


def job(name, conclusion):
    return {"name": name, "conclusion": conclusion, "status": "completed" if conclusion else "in_progress"}


def run(number, conclusion):
    return {"id": number, "html_url": f"https://x/runs/{number}", "head_sha": f"{number:040d}",
            "conclusion": conclusion, "status": "completed" if conclusion else "in_progress"}


REPORTING = job(f"{d.REPORT} / state", None)
REPORTED = job(f"{d.REPORT} / state", "success")


class Verdict(unittest.TestCase):
    def test_a_finished_run(self):
        self.assertEqual(d.verdict(run(1, "success"), [job("a", "success"), REPORTED]), [])
        self.assertEqual(d.verdict(run(1, "failure"), [job("a", "success"), job("b", "failure"), REPORTED]), ["b"])
        self.assertEqual(d.verdict(run(1, "startup_failure"), []), ["the run itself"])

    def test_the_run_that_is_just_reporting(self):
        self.assertEqual(d.verdict(run(1, None), [job("a", "success"), job("b", "skipped"), REPORTING]), [])
        self.assertEqual(d.verdict(run(1, None), [job("a", "failure"), REPORTING]), ["a"])

    def test_a_run_that_goes_on_is_not_green_yet(self):
        """GitHub lists a job only when those before it have ended, so these may not be all."""
        self.assertIsNone(d.verdict(run(1, None), [job("a", "success"), job("b", None)]))
        self.assertIsNone(d.verdict(run(1, None), [job("a", "success")]))
        self.assertIsNone(d.verdict(run(1, None), []))
        self.assertEqual(d.verdict(run(1, None), [job("a", "failure"), job("b", None)]), ["a"])

    def test_a_cancelled_run_says_nothing_but_a_time_limit_is_red(self):
        self.assertIsNone(d.verdict(run(1, "cancelled"), [job("a", "success"), job("b", "cancelled")]))
        self.assertIsNone(d.verdict(run(1, "cancelled"), [job("a", "cancelled"), job(d.REPORT, "skipped")]))
        self.assertIsNone(d.verdict(run(1, "cancelled"), [job("a", "failure"), job("b", "cancelled")]))
        self.assertEqual(d.verdict(run(1, "cancelled"), [job("a", "cancelled"), REPORTED]), ["a"])

    def test_the_report_itself_does_not_make_red(self):
        self.assertEqual(d.verdict(run(1, None), [job("a", "success"), REPORTING]), [])
        self.assertEqual(d.verdict(run(1, "success"), [job("a", "success"), job(d.REPORT, "skipped")]), [])


class GitHub:
    """Two workflows and the issues."""

    def __init__(self, runs):
        self.runs, self.issues, self.comments = runs, [], []

    def __call__(self, path, method="GET", **f):
        if m := re.search(r"workflows/([^/]+)/runs", path):
            return {"workflow_runs": [r for r, _ in self.runs[m[1]]]}
        if m := re.search(r"actions/runs/(\d+)/jobs", path):
            return {"jobs": next(j for w in self.runs.values() for r, j in w if r["id"] == int(m[1]))}
        if path.endswith("/comments"):
            self.comments.append(f["body"])
        elif method == "POST":
            self.issues.append({"number": len(self.issues) + 1, "html_url": f"https://x/issues/{len(self.issues) + 1}", "state": "open", **f})
            return self.issues[-1]
        elif method == "PATCH":
            self.issues[int(path.rsplit("/", 1)[1]) - 1].update(f)
        else:
            return [i for i in self.issues if i["state"] == "open"]


class Report(unittest.TestCase):
    def setUp(self):
        self.gh = GitHub({"a.yml": [(run(1, "success"), [job("a", "success")])], "b.yml": [(run(2, "success"), [job("b", "success")])]})
        old, d.api = d.api, self.gh
        self.addCleanup(lambda: setattr(d, "api", old))

    def tell(self):
        return d.report("o/r", "development", d.TITLE, d.red_runs("o/r", "development", ["a.yml", "b.yml"]), "someone")

    def add(self, workflow, *r):
        self.gh.runs[workflow].insert(0, r)

    def test_from_green_to_red_and_back(self):
        self.assertEqual(self.tell(), "green, nothing to report")
        self.assertEqual(self.gh.issues, [])

        self.add("a.yml", run(3, None), [job("a", "failure"), REPORTING])
        self.assertIn("opened", self.tell())
        self.assertEqual(self.gh.issues[0]["assignees"], ["someone"])
        self.assertIn("https://x/runs/3", self.gh.issues[0]["body"])

        # The other workflow of the same merge is green. That does not close the issue.
        self.add("b.yml", run(4, None), [job("b", "success"), REPORTING])
        self.assertIn("still red", self.tell())
        self.assertEqual(self.gh.comments, [])

        # The next merge breaks the other one as well.
        self.add("b.yml", run(5, None), [job("b", "failure"), REPORTING])
        self.tell()
        self.assertEqual(self.gh.comments, ["Also red: [b](https://x/runs/5)"])

        # The same one fails again with the merge after that: no new message, but the new run.
        self.add("b.yml", run(8, None), [job("b", "failure"), REPORTING])
        self.tell()
        self.assertEqual(len(self.gh.comments), 1)
        self.assertIn("https://x/runs/8", self.gh.issues[0]["body"])

        # One of them is good again, then both.
        self.add("b.yml", run(6, None), [job("b", "success"), REPORTING])
        self.assertIn("still red", self.tell())
        self.add("a.yml", run(7, None), [job("a", "success"), REPORTING])
        self.assertIn("closed", self.tell())
        self.assertEqual((len(self.gh.issues), self.gh.issues[0]["state"]), (1, "closed"))

    def test_a_cancelled_run_leaves_the_state_as_it_was(self):
        self.add("a.yml", run(3, "failure"), [job("a", "failure"), REPORTED])
        self.tell()
        self.add("a.yml", run(4, "cancelled"), [job("a", "cancelled")])
        self.assertIn("still red", self.tell())

    def test_two_issues_at_the_same_moment_become_one(self):
        self.add("a.yml", run(3, "failure"), [job("a", "failure"), REPORTED])
        for _ in range(2):
            self.gh("repos/o/r/issues", "POST", title=d.TITLE, body="")
        self.tell()
        self.assertEqual([i["state"] for i in self.gh.issues], ["open", "closed"])

    def test_the_issue_of_a_person_is_left_alone(self):
        self.gh("repos/o/r/issues", "POST", title="development is red again and again", body="")
        self.assertEqual(self.tell(), "green, nothing to report")
        self.assertEqual(self.gh.issues[0]["state"], "open")


class Wiring(unittest.TestCase):
    def test_every_watched_workflow_reports_after_all_its_jobs(self):
        for w in d.WORKFLOWS:
            text = (WORKFLOWS / w).read_text()
            jobs = re.findall(r"(?m)^  ([a-z][a-z-]*):$", text[text.index("\njobs:\n"):])
            m = re.search(r"  report:\n    name: (.*)\n    needs: \[(.*)\]\n    if: (.*)\n", text)
            self.assertIsNotNone(m, w)
            self.assertEqual(m[1], d.REPORT)
            self.assertEqual(sorted(m[2].split(", ")), sorted(set(jobs) - {"report"}), w)
            self.assertIn("!cancelled()", m[3])
            self.assertIn("github.ref == 'refs/heads/development'", m[3])

    def test_the_image_is_uploaded_only_after_a_stream(self):
        text = (WORKFLOWS / "allinone-image.yml").read_text()
        steps = [text.index(s) for s in ("name: Smoke test", "name: A real stream", "name: Login to ghcr.io", "name: Push by digest", "name: publish :dev")]
        self.assertEqual(steps, sorted(steps))
        stream = text[steps[1]:steps[2]].split("- name: Result")[0]
        self.assertIn("if: matrix.platform == 'linux/amd64'\n", stream)
        self.assertNotIn("continue-on-error", text)
        self.assertIn("needs: build\n", text[steps[4]:])


if __name__ == "__main__":
    unittest.main()

#!/usr/bin/env python3
"""Is development red? Then one open issue says so, and it closes itself when all is green.

Every workflow that tests development after a merge calls this at its end
(.github/workflows/development-state.yml), also when a failed run is repeated. It looks at the
newest run of each workflow, not only at the one that called, because the issue closes only when
all of them are green.

Red is a job that failed or ran out of time. A run that a newer merge cancelled says nothing, so
the one before it counts. While a run still goes on without a failure, the one before it counts
too.

  development_state.py show     say what is red, change nothing
  development_state.py report   open, update or close the issue

  --branch NAME, --title TEXT, --workflows A.yml,B.yml    for trying it out
"""
import argparse
import json
import os
import subprocess

# What tests development after a merge. Not deploy-stage.yml, which has an alarm of its own, and
# not secret-scan.yml: a public issue is the wrong place for what that finds.
WORKFLOWS = ["test.yml", "fresh-clone.yml", "stream-changed.yml", "allinone-image.yml", "switch-dev-image.yml",
             "real-install.yml"]
TITLE = "development is red"
REPORT = "report a red development"  # the name of the job that calls this
BAD = ("failure", "timed_out", "startup_failure")


def api(path, method="GET", **fields):
    r = subprocess.run(["gh", "api", "-X", method, path] + (["--input", "-"] if fields else []),
                       input=json.dumps(fields) if fields else None, capture_output=True, text=True)
    if r.returncode:
        raise SystemExit(f"{method} {path}: {r.stderr.strip()}")
    return json.loads(r.stdout or "null")


def verdict(run, jobs):
    """The names of the failed jobs, [] for green, None if this run does not tell."""
    tests = [j for j in jobs if not j["name"].startswith(REPORT)]
    # The report comes after all other jobs, and not at all when the run is cancelled. So where
    # it is there, the others have ended, and a cancelled one was stopped by its time limit.
    reported = any(j["name"].startswith(REPORT) and j["conclusion"] not in ("skipped", "cancelled") for j in jobs)
    bad = [j["name"] for j in tests if j["conclusion"] in BAD or (j["conclusion"] == "cancelled" and reported)]
    if run["status"] == "completed" and run["conclusion"] == "cancelled" and not reported:
        return None
    if bad:
        return bad
    if run["status"] == "completed":
        return ["the run itself"] if run["conclusion"] in BAD else []
    return [] if reported else None


def red_runs(repo, branch, workflows):
    """(workflow, run, failed jobs) for each workflow whose newest telling run is red."""
    red = []
    for w in workflows:
        runs = api(f"repos/{repo}/actions/workflows/{w}/runs?branch={branch}&event=push&per_page=10")["workflow_runs"]
        for run in runs:
            jobs = api(f"repos/{repo}/actions/runs/{run['id']}/jobs?per_page=100")["jobs"]
            bad = verdict(run, jobs)
            if bad is not None:
                if bad:
                    red.append((w, run, bad))
                break
    return red


def body(red, branch):
    lines = [f"After a merge into `{branch}` these checks failed:", ""]
    for w, run, bad in red:
        lines.append(f"- [{w.removesuffix('.yml')}]({run['html_url']}) at {run['head_sha'][:8]}: {', '.join(bad)}")
    lines += ["", "No release while this is open. It closes itself as soon as all of them are green.", "",
              "If a check failed by chance, `gh run rerun RUN --failed` repeats only that one. Please write down here "
              "which one it was: a check that fails now and then hides real faults."]
    return "\n".join(lines)


def report(repo, branch, title, red, assignee):
    found = [i for i in api(f"repos/{repo}/issues?state=open&creator=github-actions%5Bbot%5D&per_page=100")
             if i["title"] == title and "pull_request" not in i]
    found.sort(key=lambda i: i["number"])
    # Two workflows can end in the same second and both open one.
    for twin in found[1:]:
        api(f"repos/{repo}/issues/{twin['number']}", "PATCH", state="closed", state_reason="not_planned")
    issue = found[0] if found else None
    if not red:
        if issue:
            api(f"repos/{repo}/issues/{issue['number']}/comments", "POST", body=f"All checks of `{branch}` are green again.")
            api(f"repos/{repo}/issues/{issue['number']}", "PATCH", state="closed", state_reason="completed")
            return f"closed {issue['html_url']}"
        return "green, nothing to report"
    text = body(red, branch)
    if not issue:
        fields = {"assignees": [assignee]} if assignee else {}
        issue = api(f"repos/{repo}/issues", "POST", title=title, body=text, **fields)
        return f"opened {issue['html_url']}"
    if text != issue["body"]:
        # A check that was red already is only brought up to date.
        new = [f"[{w.removesuffix('.yml')}]({run['html_url']})" for w, run, _ in red
               if f"[{w.removesuffix('.yml')}](" not in (issue["body"] or "")]
        api(f"repos/{repo}/issues/{issue['number']}", "PATCH", body=text)
        if new:
            api(f"repos/{repo}/issues/{issue['number']}/comments", "POST", body="Also red: " + ", ".join(new))
    return f"still red, see {issue['html_url']}"


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("command", choices=["show", "report"])
    p.add_argument("--branch", default="development")
    p.add_argument("--title", default=TITLE)
    p.add_argument("--workflows", default=",".join(WORKFLOWS))
    p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", "MatrixMedia-Project/matrixmedia"))
    # Whoever merged. GitHub tells the person an issue is assigned to.
    p.add_argument("--assignee", default=os.environ.get("GITHUB_ACTOR", ""))
    a = p.parse_args()
    red = red_runs(a.repo, a.branch, a.workflows.split(","))
    print(body(red, a.branch) if red else f"{a.branch} is green")
    if a.command == "report":
        print(report(a.repo, a.branch, a.title, red, a.assignee))


if __name__ == "__main__":
    main()

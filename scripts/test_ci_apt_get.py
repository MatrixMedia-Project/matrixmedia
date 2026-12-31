#!/usr/bin/env python3
"""Tests of ci-apt-get.sh, with a pretend apt-get whose servers can be slow: python3 scripts/test_ci_apt_get.py"""
import os, pathlib, re, subprocess, tempfile, unittest

SCRIPT = pathlib.Path(__file__).with_name("ci-apt-get.sh")
# Asks the server with the lowest number, like apt. A server whose name has "slow" in it needs 3 s
# (the limit is set to 1). `held` names a file: while it is there, another process holds the lock.
APT = r"""#!/usr/bin/env bash
server="$(sort -t: -k3 -n "$MIRRORS" | head -1 | cut -f1)"
echo "$* | $server" >> "$CALLS"
if [ -e "$HELD" ]; then
  rm "$HELD"; echo "E: Unable to acquire the dpkg frontend lock (/x), is another process using it?"; exit 100
fi
case "$*" in *no-such-package*) echo "E: Unable to locate package no-such-package"; exit 100 ;; esac
[ -e "$DONE" ] && exit 0                     # already downloaded
case "$server" in *slow*) sleep 3 ;; esac
case "$*" in *--download-only*) touch "$DONE" ;; esac
exit 0
"""


class AptGet(unittest.TestCase):
    def run_it(self, servers, *args, where="github-hosted", held=False):
        d = pathlib.Path(self.enterContext(tempfile.TemporaryDirectory()))
        mirrors = d / "apt-mirrors.txt"
        mirrors.write_text("".join(f"http://{s}/ubuntu/\tpriority:{n}\n" for n, s in enumerate(servers, 1)))
        if held:
            (d / "held").touch()
        for name, text in (("apt-get", APT), ("sudo", '#!/bin/sh\nexec "$@"\n')):
            (d / name).write_text(text)
            (d / name).chmod(0o755)
        text = SCRIPT.read_text().replace("/etc/apt/apt-mirrors.txt", str(mirrors))
        text = re.sub(r"^slow_s=\d+", "slow_s=1", text, flags=re.M)
        env = dict(os.environ, PATH=f"{d}:{os.environ['PATH']}", RUNNER_ENVIRONMENT=where, MIRRORS=str(mirrors),
                   CALLS=str(d / "calls"), HELD=str(d / "held"), DONE=str(d / "done"), APT_LOCK_PAUSE="1")
        r = subprocess.run(["bash", "-c", text, "ci-apt-get.sh", *args], env=env, capture_output=True, text=True, timeout=60)
        self.out, self.mirrors = r.stdout + r.stderr, mirrors.read_text()
        self.calls = [c.split(" | ") for c in (d / "calls").read_text().splitlines()]
        return r.returncode

    def servers_asked(self):
        return [re.search("//([^/]+)", server)[1] for _, server in self.calls]

    def test_a_good_server_is_kept(self):
        for command, times in ((["update", "-qq"], 1), (["install", "-y", "ffmpeg"], 2)):
            with self.subTest(command):
                self.assertEqual(self.run_it(["good", "other"], *command), 0)
                self.assertEqual(self.servers_asked(), ["good"] * times)
                self.assertNotIn("::notice::", self.out)

    def test_a_slow_server_is_left_for_the_next_one(self):
        for command in (["update", "-qq"], ["install", "-y", "ffmpeg"]):
            with self.subTest(command):
                self.assertEqual(self.run_it(["slow", "good"], *command), 0)
                self.assertEqual(self.servers_asked()[:2], ["slow", "good"])
                self.assertIn("::notice::", self.out)
                self.assertRegex(self.mirrors, "^http://slow/ubuntu/\tpriority:3\nhttp://good/ubuntu/\tpriority:2\n$")

    def test_the_last_server_gets_all_the_time_it_needs(self):
        self.assertEqual(self.run_it(["slow1", "slow2", "slow3"], "install", "-y", "ffmpeg"), 0)
        self.assertEqual(self.servers_asked(), ["slow1", "slow2", "slow3"])
        self.assertEqual(re.findall(r"priority:(\d+)", self.mirrors), ["4", "5", "3"])

    def test_only_a_download_is_ever_stopped(self):
        # Stopping apt while it unpacks would leave half-installed packages behind.
        self.run_it(["slow", "good"], "install", "-y", "ffmpeg")
        self.assertEqual(len(self.calls), 2)
        self.assertTrue(all("--download-only" in args for args, _ in self.calls[:-1]), self.calls)
        self.assertNotIn("--download-only", self.calls[-1][0])

    def test_nothing_changes_on_our_own_machines(self):
        self.assertEqual(self.run_it(["slow", "good"], "install", "-y", "ffmpeg", where="self-hosted"), 0)
        self.assertEqual(self.servers_asked(), ["slow"])
        self.assertIn("slow/ubuntu/\tpriority:1", self.mirrors)

    def test_a_held_lock_is_waited_for_and_is_not_a_slow_server(self):
        self.assertEqual(self.run_it(["good", "other"], "install", "-y", "ffmpeg", held=True), 0)
        self.assertIn("another process holds an apt lock", self.out)
        self.assertEqual(set(self.servers_asked()), {"good"})

    def test_a_real_error_fails_at_once(self):
        self.assertEqual(self.run_it(["good", "other"], "install", "-y", "no-such-package"), 100)
        self.assertEqual(len(self.calls), 1)


if __name__ == "__main__":
    unittest.main()

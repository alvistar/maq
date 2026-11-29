import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest


ROOT = Path(__file__).resolve().parents[1]
GATE = ROOT / ".github/scripts/check-release-version.sh"


def release_jobs():
    workflow = subprocess.check_output(
        [
            "ruby", "-ryaml", "-rjson", "-e",
            "puts JSON.generate(YAML.load_file(ARGV.fetch(0)))",
            ROOT / ".github/workflows/release.yml",
        ],
        text=True,
    )
    return json.loads(workflow)["jobs"]


def workflow_step(job, name):
    step = next(step for step in release_jobs()[job]["steps"] if step.get("name") == name)
    return ["bash", "-eo", "pipefail", "-c", step["run"]]


def stub_command(folder, name, script):
    command = folder / name
    command.write_text("#!/usr/bin/env bash\nset -eu\n" + script)
    command.chmod(0o755)


class ReleaseScaffoldTest(unittest.TestCase):
    def test_version_and_changelog_at_the_ci_gate(self):
        version = (ROOT / "VERSION").read_text().strip()
        self.assertIn("## [Unreleased]", (ROOT / "CHANGELOG.md").read_text().splitlines())

        with tempfile.TemporaryDirectory(dir=ROOT / "target") as scratch:
            fixture = Path(scratch)
            (fixture / "Cargo.toml").write_text((ROOT / "Cargo.toml").read_text())
            (fixture / "Cargo.lock").write_text((ROOT / "Cargo.lock").read_text())
            (fixture / "src").mkdir()
            (fixture / "src/main.rs").touch()

            for version_file_value, ref_type, ref, diagnostic in (
                (version, "tag", f"v{version}", ""),
                (version, "tag", version, ""),
                (version, "tag", f"maq-v{version}", "does not match VERSION"),
                (version, "tag", "v999.0.0", "does not match VERSION"),
                (version, "branch", "main", ""),
                ("999.0.0", "tag", "v999.0.0", "Cargo package version"),
                ("999.0.0", "branch", "main", "Cargo package version"),
            ):
                with self.subTest(version=version_file_value, ref=ref):
                    (fixture / "VERSION").write_text(f"{version_file_value}\n")
                    check = subprocess.run(
                        ["bash", GATE],
                        cwd=fixture,
                        env={**os.environ, "GITHUB_REF_TYPE": ref_type, "GITHUB_REF_NAME": ref},
                        capture_output=True,
                        text=True,
                    )
                    if diagnostic:
                        self.assertNotEqual(check.returncode, 0)
                        self.assertIn(diagnostic, check.stderr)
                    else:
                        self.assertEqual(check.returncode, 0, check.stderr)

            (fixture / "VERSION").write_text(f"{version}\n")
            lock = fixture / "Cargo.lock"
            locked_package = f'name = "maq"\nversion = "{version}"'
            lock_content = lock.read_text()
            self.assertIn(locked_package, lock_content)
            lock.write_text(lock_content.replace(locked_package, 'name = "maq"\nversion = "999.0.0"'))
            check = subprocess.run(
                ["bash", GATE],
                cwd=fixture,
                env={**os.environ, "GITHUB_REF_TYPE": "branch"},
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(check.returncode, 0)
            self.assertIn("lock file", check.stderr)

    def test_dist_plan(self):
        result = subprocess.run(
            ["dist", "plan", "--output-format=json"],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = json.loads(result.stdout)
        version = (ROOT / "VERSION").read_text().strip()
        self.assertEqual(plan["announcement_tag"], f"v{version}")
        archives = {
            name: artifact["target_triples"]
            for name, artifact in plan["artifacts"].items()
            if artifact["kind"] == "executable-zip"
        }
        self.assertEqual(archives, {"maq-aarch64-apple-darwin.tar.xz": ["aarch64-apple-darwin"]})
        self.assertEqual(
            [name for name, artifact in plan["artifacts"].items() if artifact["kind"] == "installer"],
            ["maq.rb"],
        )
        self.assertEqual(plan["artifacts"]["maq.rb"]["install_hint"], "brew install alvistar/tap/maq")

    def test_release_hosting_requires_a_successful_gated_plan(self):
        jobs = release_jobs()
        steps = jobs["plan"]["steps"]
        gate = next(
            (
                index for index, step in enumerate(steps)
                if step.get("run") == "bash .github/scripts/check-release-version.sh"
            ),
            None,
        )
        self.assertIsNotNone(gate, "release plan must run the VERSION gate")
        self.assertLess(gate, next(index for index, step in enumerate(steps) if step.get("id") == "plan"))
        self.assertNotIn("if", steps[gate])
        self.assertFalse(steps[gate].get("continue-on-error", False))
        self.assertIn("plan", jobs["host"]["needs"])
        self.assertIn("needs.plan.result == 'success'", jobs["host"]["if"])
        publish_job = jobs["publish-homebrew-formula"]
        self.assertIn("host", publish_job["needs"])
        self.assertEqual(publish_job["steps"][0]["with"]["repository"], "alvistar/homebrew-tap")
        uploads = [
            step for job in jobs.values() for step in job["steps"]
            if step.get("uses", "").startswith("actions/upload-artifact@")
        ]
        self.assertTrue(uploads)
        for step in uploads:
            self.assertTrue(step["with"].get("overwrite"), step["with"]["name"])

    def test_release_hosting_rejects_a_missing_archive(self):
        steps = release_jobs()["host"]["steps"]
        names = [step.get("name") for step in steps]
        self.assertIn("Check release assets", names)
        index = names.index("Check release assets")
        self.assertLess(index, names.index("Create GitHub Release"))
        self.assertNotIn("if", steps[index])
        self.assertFalse(steps[index].get("continue-on-error", False))

        archive = "maq-aarch64-apple-darwin.tar.xz"
        with tempfile.TemporaryDirectory(dir=ROOT / "target") as scratch:
            fixture = Path(scratch)
            manifest = {"releases": [{"artifacts": [archive, "maq.rb"]}]}
            (fixture / "dist-manifest.json").write_text(json.dumps(manifest))
            artifacts = fixture / "artifacts"
            artifacts.mkdir()
            (artifacts / "maq.rb").write_text("test formula\n")
            command = ["bash", "-eo", "pipefail", "-c", steps[index]["run"]]
            missing = subprocess.run(command, cwd=fixture, capture_output=True, text=True)
            self.assertNotEqual(missing.returncode, 0)
            self.assertIn(archive, missing.stderr)
            (artifacts / archive).write_text("test archive\n")
            subprocess.run(command, cwd=fixture, check=True)

    def test_generated_homebrew_formula_has_no_service(self):
        build = subprocess.run(
            ["dist", "build", "--artifacts=host", "--target=aarch64-apple-darwin", "--output-format=json"],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        self.assertEqual(build.returncode, 0, build.stderr)
        formula = Path(json.loads(build.stdout)["artifacts"]["maq.rb"]["path"])
        content = formula.read_text()
        version = (ROOT / "VERSION").read_text().strip()
        self.assertIn(f'version "{version}"', content)
        self.assertIn(f'https://github.com/alvistar/maq/releases/download/v{version}/', content)
        self.assertIn('bin.install "maq"', content)
        self.assertNotRegex(content, r"(?m)^\s*service\s+do\b")
        subprocess.run(["ruby", "-c", formula], check=True, capture_output=True)

    def test_host_retry_requires_the_same_published_assets(self):
        command = workflow_step("host", "Create GitHub Release")
        with tempfile.TemporaryDirectory(dir=ROOT / "target") as scratch:
            fixture = Path(scratch)
            (fixture / "artifacts").mkdir()
            asset = fixture / "artifacts/maq.rb"
            asset.write_text("test formula\n")
            digest = hashlib.sha256(asset.read_bytes()).hexdigest()
            stub_command(fixture, "git", """\
if [[ "$1" == ls-remote ]]; then
    echo "tag-object refs/tags/v0.1.0"
    echo "$REMOTE_COMMIT refs/tags/v0.1.0^{}"
else
    echo "test-commit"
fi
""")
            stub_command(fixture, "gh", """\
if [[ "$1" == api ]]; then
    if [[ ! -f published.json ]]; then
        echo "gh: Not Found (HTTP 404)" >&2
        exit 1
    fi
    cat published.json
else
    printf '%s\\n' "$*" >> create.log
    if [[ "$CREATE_RESULT" == lost ]]; then
        cp response.json published.json
    fi
    [[ "$CREATE_RESULT" == ok ]]
fi
""")
            env = {
                **os.environ, "PATH": f"{fixture}:{os.environ['PATH']}",
                "RUNNER_TEMP": scratch, "RELEASE_TAG": "v0.1.0", "REMOTE_COMMIT": "test-commit",
                "PRERELEASE_FLAG": "", "ANNOUNCEMENT_TITLE": "Maq", "ANNOUNCEMENT_BODY": "",
                "CREATE_RESULT": "ok",
            }
            subprocess.run(command, cwd=fixture, env=env, check=True, capture_output=True)
            self.assertIn("--verify-tag", (fixture / "create.log").read_text())
            (fixture / "create.log").unlink()

            published = {
                "draft": False, "prerelease": False, "tag_name": "v0.1.0",
                "assets": [{"name": "maq.rb", "state": "uploaded", "digest": f"sha256:{digest}"}],
            }
            (fixture / "response.json").write_text(json.dumps(published))
            env["CREATE_RESULT"] = "lost"
            subprocess.run(command, cwd=fixture, env=env, check=True, capture_output=True)
            self.assertTrue((fixture / "create.log").exists())
            (fixture / "create.log").unlink()
            env["CREATE_RESULT"] = "failed"
            for change, success in (({}, True), ({"draft": True}, False), ({"assets": []}, False)):
                with self.subTest(change=change):
                    (fixture / "published.json").write_text(json.dumps({**published, **change}))
                    run = subprocess.run(command, cwd=fixture, env=env, capture_output=True, text=True)
                    self.assertEqual(run.returncode == 0, success, run.stderr)
            asset.write_text("different formula\n")
            (fixture / "published.json").write_text(json.dumps(published))
            run = subprocess.run(command, cwd=fixture, env=env, capture_output=True, text=True)
            self.assertNotEqual(run.returncode, 0)
            self.assertFalse((fixture / "create.log").exists())
            asset.write_text("test formula\n")
            run = subprocess.run(
                command, cwd=fixture, env={**env, "REMOTE_COMMIT": "different-commit"},
                capture_output=True, text=True,
            )
            self.assertNotEqual(run.returncode, 0)
            self.assertIn("no longer points to the checked-out commit", run.stderr)

    def test_tap_advances_and_refuses_stale_or_conflicting_retries(self):
        command = workflow_step("publish-homebrew-formula", "Commit formula files")
        git = subprocess.check_output(["which", "git"], text=True).strip()
        with tempfile.TemporaryDirectory(dir=ROOT / "target") as scratch:
            fixture = Path(scratch)
            subprocess.run([git, "init", "--quiet"], cwd=fixture, check=True)
            subprocess.run(
                [
                    git, "-c", "user.name=Test", "-c", "user.email=test@example.invalid",
                    "-c", "commit.gpgsign=false", "commit", "--quiet", "--allow-empty",
                    "-m", "Initial tap",
                ],
                cwd=fixture,
                check=True,
            )
            (fixture / "Formula").mkdir()
            (fixture / "release-formula").mkdir()
            formula = fixture / "release-formula/maq.rb"
            stub_command(fixture, "brew", "exit 91\n")
            stub_command(fixture, "git", """\
if [[ "$1" == push ]]; then
    printf '%s\\n' "$*" >> push.log
else
    exec "$REAL_GIT" "$@"
fi
""")
            env = {
                **os.environ, "PATH": f"{fixture}:{os.environ['PATH']}", "REAL_GIT": git,
                "GITHUB_USER": "Test", "GITHUB_EMAIL": "test@example.invalid",
                "GIT_CONFIG_GLOBAL": str(fixture / "gitconfig"),
            }
            for version, content, success, pushed in (
                ("0.2.0", "", True, True),
                ("0.10.0", "", True, True),
                ("0.10.0", "", True, False),
                ("0.10.0", "# different\n", False, False),
                ("0.2.0", "", False, False),
                ("unexpected", "", False, False),
            ):
                with self.subTest(version=version, content=content):
                    formula.write_text(f'  version "{version}"\n{content}')
                    plan = {"releases": [{"app_version": version, "artifacts": ["maq.rb"]}]}
                    result = subprocess.run(
                        command, cwd=fixture, env={**env, "PLAN": json.dumps(plan)},
                        capture_output=True, text=True,
                    )
                    self.assertEqual(result.returncode == 0, success, result.stderr)
                    log = fixture / "push.log"
                    self.assertEqual(log.exists(), pushed)
                    if pushed:
                        self.assertEqual(log.read_text().splitlines(), ["push origin HEAD"])
                        log.unlink()
            committed = subprocess.check_output(
                [git, "show", "HEAD:Formula/maq.rb"], cwd=fixture, text=True,
            )
            self.assertEqual(committed, '  version "0.10.0"\n')
            formula.unlink()
            plan = {"releases": [{"app_version": "0.10.0", "artifacts": ["maq.rb"]}]}
            result = subprocess.run(
                command, cwd=fixture, env={**env, "PLAN": json.dumps(plan)},
                capture_output=True, text=True,
            )
            self.assertNotEqual(result.returncode, 0)
            self.assertIn("Downloaded formula", result.stderr)


if __name__ == "__main__":
    (ROOT / "target").mkdir(exist_ok=True)
    unittest.main()

import hashlib
import importlib.util
import json
from pathlib import Path
import re
import shutil
import subprocess
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("package_repos", Path(__file__).with_name("package_repos.py"))
repos = importlib.util.module_from_spec(spec)
spec.loader.exec_module(repos)

RELEASE = [
    "sofka_{v}_amd64.deb", "sofka_{v}_arm64.deb",
    "sofka-{v}-1.x86_64.rpm", "sofka-{v}-1.aarch64.rpm",
    "sofka-{v}-1-x86_64.pkg.tar.zst", "sofka-{v}-1-aarch64.pkg.tar.zst",
    "sofka_{v}_x86_64.apk", "sofka_{v}_aarch64.apk",
]


def release_fixture(root, *versions):
    for version in versions:
        directory = root / ("v" + version)
        directory.mkdir(parents=True)
        for name in RELEASE:
            (directory / name.format(v=version)).write_bytes(version.encode())
    return root


class ClassifyTest(unittest.TestCase):
    def test_release_package_names(self):
        self.assertEqual(repos.classify("sofka_0.31.1_amd64.deb"), ("deb", "amd64", "0.31.1"))
        self.assertEqual(repos.classify("sofka-0.31.1-1.aarch64.rpm"), ("rpm", "aarch64", "0.31.1"))
        self.assertEqual(repos.classify("sofka-0.31.1-1-x86_64.pkg.tar.zst"), ("arch", "x86_64", "0.31.1"))
        self.assertEqual(repos.classify("sofka_0.31.1_aarch64.apk"), ("alpine", "aarch64", "0.31.1"))

    def test_rejects_unknown_files(self):
        for name in ("sofka-v0.31.1-x86_64-unknown-linux-gnu.tar.gz", "sofka_0.31.1_i386.deb", "other_1.0_amd64.deb"):
            with self.subTest(name=name), self.assertRaises(ValueError):
                repos.classify(name)

    def test_versions_sort_numerically(self):
        self.assertEqual(sorted(["0.29.10", "0.29.9", "0.30.0"], key=repos.version_key), ["0.29.9", "0.29.10", "0.30.0"])


class LayoutTest(unittest.TestCase):
    def test_places_packages_per_repository_format(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            packages = release_fixture(root / "packages", "0.29.10", "0.29.9", "0.30.0")
            (packages / "v0.30.0/SHA256SUMS").write_text("")
            tree = root / "tree"
            versions = repos.layout(packages, tree)
            files = sorted(path.relative_to(tree).as_posix() for path in tree.rglob("*") if path.is_file())

        self.assertEqual(versions["deb"], ["0.29.9", "0.29.10", "0.30.0"])
        self.assertEqual(versions["arch"], ["0.30.0"])
        self.assertIn("deb/pool/main/s/sofka/sofka_0.29.9_arm64.deb", files)
        self.assertIn("rpm/aarch64/sofka-0.29.10-1.aarch64.rpm", files)
        self.assertIn("alpine/x86_64/sofka-0.30.0.apk", files)
        self.assertEqual([name for name in files if name.startswith("arch/")],
                         ["arch/aarch64/sofka-0.30.0-1-aarch64.pkg.tar.zst", "arch/x86_64/sofka-0.30.0-1-x86_64.pkg.tar.zst"])
        self.assertEqual(len(files), 3 * 6 + 2)

    def test_rejects_a_release_without_every_architecture(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            packages = release_fixture(root / "packages", "0.30.0", "0.31.0")
            (packages / "v0.31.0/sofka-0.31.0-1.aarch64.rpm").unlink()
            with self.assertRaisesRegex(ValueError, r"v0.31.0 is missing packages: \[\('rpm', 'aarch64'\)\]"):
                repos.layout(packages, root / "tree")

    def test_rejects_mixed_versions_in_a_release(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            packages = release_fixture(root / "packages", "0.31.0")
            (packages / "v0.31.0/sofka_0.31.0_arm64.deb").rename(packages / "v0.31.0/sofka_0.30.0_arm64.deb")
            with self.assertRaisesRegex(ValueError, "different versions"):
                repos.layout(packages, root / "tree")

    def test_rejects_a_version_in_two_releases(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            packages = release_fixture(root / "packages", "0.31.0")
            shutil.copytree(packages / "v0.31.0", packages / "copy")
            with self.assertRaisesRegex(ValueError, "more than one release"):
                repos.layout(packages, root / "tree")

    def test_requires_packages(self):
        with tempfile.TemporaryDirectory() as temporary:
            with self.assertRaises(ValueError):
                repos.layout(Path(temporary), Path(temporary) / "tree")


class TreeTest(unittest.TestCase):
    def complete_tree(self, tree):
        for name in ("sofka.asc", "rpm/sofka.repo", "alpine/sofka.rsa.pub", "deb/dists/stable/InRelease",
                     "deb/pool/main/s/sofka/sofka_1.0.0_amd64.deb", "rpm/x86_64/sofka-1.0.0-1.x86_64.rpm",
                     "rpm/x86_64/repodata/repomd.xml", "rpm/x86_64/repodata/repomd.xml.asc",
                     "arch/x86_64/sofka-1.0.0-1-x86_64.pkg.tar.zst", "arch/x86_64/sofka-1.0.0-1-x86_64.pkg.tar.zst.sig",
                     "arch/x86_64/sofka.db", "arch/x86_64/sofka.db.sig", "arch/x86_64/sofka.files",
                     "arch/x86_64/sofka.files.sig", "alpine/x86_64/sofka-1.0.0.apk", "alpine/x86_64/APKINDEX.tar.gz"):
            path = tree / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(name)
        for arch in ("amd64", "arm64"):
            index = tree / f"deb/dists/stable/main/binary-{arch}/Packages"
            index.parent.mkdir(parents=True)
            index.write_text("Package: sofka\nFilename: pool/main/s/sofka/sofka_1.0.0_amd64.deb\n" if arch == "amd64" else "")
            index.with_suffix(".gz").write_text("")

    def test_complete_tree_passes(self):
        with tempfile.TemporaryDirectory() as temporary:
            tree = Path(temporary)
            self.complete_tree(tree)
            repos.check_tree(tree)

    def test_missing_signature_fails(self):
        with tempfile.TemporaryDirectory() as temporary:
            tree = Path(temporary)
            self.complete_tree(tree)
            (tree / "arch/x86_64/sofka-1.0.0-1-x86_64.pkg.tar.zst.sig").unlink()
            with self.assertRaisesRegex(ValueError, "pkg.tar.zst.sig"):
                repos.check_tree(tree)

    def test_unindexed_debian_package_fails(self):
        with tempfile.TemporaryDirectory() as temporary:
            tree = Path(temporary)
            self.complete_tree(tree)
            (tree / "deb/pool/main/s/sofka/sofka_1.0.1_amd64.deb").write_text("")
            with self.assertRaisesRegex(ValueError, "amd64"):
                repos.check_tree(tree)

    def test_symlinks_become_files(self):
        with tempfile.TemporaryDirectory() as temporary:
            tree = Path(temporary)
            self.complete_tree(tree)
            database = tree / "arch/x86_64/sofka.db"
            database.unlink()
            (tree / "arch/x86_64/sofka.db.tar.zst").write_bytes(b"database")
            database.symlink_to("sofka.db.tar.zst")
            with self.assertRaisesRegex(ValueError, "symlinks"):
                repos.check_tree(tree)
            repos.materialize_links(tree)
            repos.check_tree(tree)
            self.assertFalse(database.is_symlink())
            self.assertEqual(database.read_bytes(), b"database")


class ChecksumTest(unittest.TestCase):
    def test_assets_must_match_release_checksums(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            (directory / "sofka_1.0.0_amd64.deb").write_bytes(b"package")
            digest = hashlib.sha256(b"package").hexdigest()
            (directory / "SHA256SUMS").write_text(f"{digest}  sofka_1.0.0_amd64.deb\n{'0' * 64}  other.tar.gz\n")
            repos.verify_checksums(directory)
            (directory / "sofka_1.0.0_amd64.deb").write_bytes(b"tampered")
            with self.assertRaises(ValueError):
                repos.verify_checksums(directory)


class UploadTest(unittest.TestCase):
    NOW = 1_800_000_000

    def upload(self, current, published, manifest=None):
        listing = "\n".join(published + ([repos.MANIFEST] if manifest is not None else []))
        deleted = []

        def output(*args):
            return listing if args[1] == "lsf" else json.dumps(manifest)

        def run(*args, **kwargs):
            if args[1] == "delete":
                deleted.extend(Path(args[args.index("--files-from-raw") + 1]).read_text().splitlines())

        with tempfile.TemporaryDirectory() as temporary:
            tree = Path(temporary)
            for name in current:
                (tree / name).parent.mkdir(parents=True, exist_ok=True)
                (tree / name).write_text(name)
            with patch.object(repos, "output", side_effect=output), patch.object(repos, "run", side_effect=run) as mock:
                repos.upload(tree, "r2:bucket", now=self.NOW)
        calls = [call.args for call in mock.call_args_list]
        return calls, deleted, json.loads(mock.call_args_list[-1].kwargs["input"])

    def test_packages_then_referenced_metadata_then_entry_points(self):
        calls, _, _ = self.upload(["deb/dists/stable/InRelease"], [])
        self.assertEqual([call[1] for call in calls], ["copy", "copy", "copy", "rcat"])
        packages, referenced, entry_points = ([str(argument) for argument in call] for call in calls[:3])

        def rules(command):
            return [command[index + 1] for index, argument in enumerate(command) if argument == "--filter"]

        self.assertEqual(packages[packages.index("--header-upload") + 1], repos.PACKAGE_CACHE)
        self.assertEqual(referenced[referenced.index("--header-upload") + 1], repos.METADATA_CACHE)
        self.assertEqual(entry_points[entry_points.index("--header-upload") + 1], repos.METADATA_CACHE)
        self.assertEqual(rules(packages)[-1], "- *")
        self.assertIn("- /rpm/*/repodata/repomd.xml", rules(referenced))
        self.assertIn("- *.deb", rules(referenced))
        self.assertEqual(rules(referenced)[-1], "+ *")
        self.assertEqual(rules(entry_points), [*("+ " + pattern for pattern in repos.ENTRY_POINTS), "- *"])

    def test_retention_starts_when_a_file_leaves_the_indexes(self):
        expired = self.NOW - repos.RETENTION - 1
        recent = self.NOW - repos.RETENTION + 60
        calls, deleted, manifest = self.upload(
            current=["sofka.asc", "rpm/x86_64/new.rpm"],
            published=["sofka.asc", "rpm/x86_64/just-dropped.rpm", "rpm/x86_64/expired.rpm",
                       "rpm/x86_64/recent.rpm", "rpm/x86_64/unknown.rpm"],
            # just-dropped.rpm was in the indexes at the previous publish, long ago.
            manifest={"sofka.asc": None, "rpm/x86_64/just-dropped.rpm": None, "rpm/x86_64/expired.rpm": expired,
                      "rpm/x86_64/recent.rpm": recent, "rpm/x86_64/gone.rpm": expired},
        )
        self.assertEqual(deleted, ["rpm/x86_64/expired.rpm"])
        self.assertEqual([call[1] for call in calls], ["copy", "copy", "copy", "delete", "rcat"])
        self.assertEqual(manifest, {"sofka.asc": None, "rpm/x86_64/new.rpm": None,
                                    "rpm/x86_64/just-dropped.rpm": self.NOW, "rpm/x86_64/recent.rpm": recent,
                                    "rpm/x86_64/unknown.rpm": self.NOW})

    def test_without_a_manifest_nothing_is_removed(self):
        calls, deleted, manifest = self.upload(current=["sofka.asc"], published=["sofka.asc", "rpm/x86_64/old.rpm"])
        self.assertEqual(deleted, [])
        self.assertNotIn("delete", [call[1] for call in calls])
        self.assertEqual(manifest, {"sofka.asc": None, "rpm/x86_64/old.rpm": self.NOW})


class ContainerIsolationTest(unittest.TestCase):
    PACKAGE_MANAGER_RE = re.compile(r"\b(?:apt-get|dnf|apk)\b")

    @staticmethod
    def volumes(args):
        return [str(args[i + 1]) for i, arg in enumerate(args) if arg == "--volume"]

    @staticmethod
    def flag_value(args, flag):
        return str(args[args.index(flag) + 1])

    def test_build_isolates_signing_keys_from_networked_package_installs(self):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            packages = release_fixture(root / "packages", "0.31.0")
            keys = root / "keys"
            keys.mkdir()
            tree = root / "tree"
            with patch.object(repos, "run") as mock_run, patch.object(repos, "check_tree"):
                repos.build(packages, keys, tree)

        build_calls = []
        run_calls = []
        rm_calls = []
        for call in mock_run.call_args_list:
            args = [str(a) for a in call.args]
            self.assertEqual(args[0], "docker")
            if args[1] == "build":
                build_calls.append((args, call.kwargs))
            elif args[1] == "run":
                run_calls.append((args, call.kwargs))
            elif args[1:3] == ["image", "rm"]:
                rm_calls.append(args)
            else:
                self.fail(f"Unexpected docker command: {args}")

        # Phase 1: build tool images with no /keys mount and no host build context.
        built_tags = []
        for args, kwargs in build_calls:
            self.assertEqual(args[-1], "-")
            self.assertEqual(self.volumes(args), [])
            self.assertNotIn("--mount", args)
            self.assertFalse(any("/keys" in arg for arg in args))
            dockerfile = kwargs["input"]
            self.assertNotIn("/keys", dockerfile)
            built_tags.append(self.flag_value(args, "--tag"))

        self.assertEqual(len(built_tags), 3)
        self.assertEqual(sorted(tag.split(":")[0] for tag in built_tags),
                         ["sofka-repo-tools-alpine", "sofka-repo-tools-deb", "sofka-repo-tools-rpm"])

        # Every ephemeral tool image must be cleaned up.
        removed_tags = [args[-1] for args in rm_calls]
        self.assertEqual(removed_tags, built_tags)

        # Phase 2: every signing container mounting /keys runs offline without package managers.
        keys_runs = 0
        alpine_prepare_runs = 0
        for args, _ in run_calls:
            vols = self.volumes(args)
            script = args[-1]
            self.assertEqual(self.flag_value(args, "--network"), "none")
            self.assertEqual(self.flag_value(args, "--cap-drop"), "ALL")
            self.assertIn("no-new-privileges:true", args)
            key_mounts = [vol for vol in vols if vol.endswith(":/keys:ro") or vol.endswith(":/keys:rw")]
            if key_mounts:
                keys_runs += 1
                self.assertTrue(all(vol.endswith(":/keys:ro") for vol in key_mounts))
                self.assertIsNone(self.PACKAGE_MANAGER_RE.search(script),
                                  f"Container mounting /keys must not invoke package managers: {script}")
            else:
                # Alpine index generation runs offline with /repo only and without /keys.
                self.assertFalse(any("/keys" in vol for vol in vols))
                self.assertIn("apk index", script)
                alpine_prepare_runs += 1

        self.assertEqual(keys_runs, len(repos.CONTAINERS))
        self.assertEqual(alpine_prepare_runs, 1)

        # Arch signing runs emulated on linux/amd64.
        arch_runs = [args for args, _ in run_calls if "archlinux:base" in args]
        self.assertEqual(len(arch_runs), 1)
        self.assertEqual(self.flag_value(arch_runs[0], "--platform"), "linux/amd64")

    def test_tool_image_is_removed_even_when_signing_fails(self):
        calls = []

        def fake_run(*args, **kwargs):
            argv = [str(a) for a in args]
            calls.append(argv)
            if argv[:2] == ["docker", "run"]:
                raise subprocess.CalledProcessError(1, argv)

        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            packages = release_fixture(root / "packages", "0.31.0")
            keys = root / "keys"
            keys.mkdir()
            with patch.object(repos, "run", side_effect=fake_run):
                with self.assertRaises(subprocess.CalledProcessError):
                    repos.build(packages, keys, root / "tree")

        build_args = [argv for argv in calls if argv[:2] == ["docker", "build"]]
        rm_args = [argv for argv in calls if argv[:3] == ["docker", "image", "rm"]]
        self.assertEqual(len(build_args), 1)
        self.assertEqual(len(rm_args), 1)
        self.assertEqual(rm_args[0][-1], self.flag_value(build_args[0], "--tag"))

    def test_keygen_isolates_key_generation_from_package_installs(self):
        with tempfile.TemporaryDirectory() as temporary:
            out = Path(temporary) / "keys"
            with patch.object(repos, "run") as mock_run:
                repos.keygen(out)

        calls = [[str(a) for a in call.args] for call in mock_run.call_args_list]
        self.assertEqual([argv[:2] for argv in calls], [["docker", "build"], ["docker", "run"], ["docker", "image"]])
        build_args, run_args, rm_args = calls
        self.assertEqual(build_args[-1], "-")
        self.assertFalse(any("/keys" in arg for arg in build_args))
        self.assertEqual(self.flag_value(run_args, "--network"), "none")
        self.assertEqual(self.flag_value(run_args, "--cap-drop"), "ALL")
        self.assertTrue(any(vol.endswith(":/keys:rw") for vol in self.volumes(run_args)))
        self.assertIsNone(self.PACKAGE_MANAGER_RE.search(run_args[-1]))
        self.assertEqual(rm_args[-1], self.flag_value(build_args, "--tag"))

    def test_container_rejects_networked_keys_mount(self):
        with tempfile.TemporaryDirectory() as temporary:
            with patch.object(repos, "run") as mock_run:
                with self.assertRaisesRegex(ValueError, "--network none"):
                    repos.container("debian:stable", "true", (Path(temporary), "/keys", "ro"), network="host")
                mock_run.assert_not_called()

    def test_container_scripts_have_valid_shell_syntax(self):
        for name, spec in {**repos.CONTAINERS, "keygen": repos.KEYGEN}.items():
            for phase, script in (("install", spec.install), ("prepare", spec.prepare), ("sign", spec.sign)):
                if script:
                    with self.subTest(container=name, phase=phase):
                        subprocess.run(["sh", "-n"], input=script, text=True, check=True)


class OpensuseGuardTest(unittest.TestCase):
    def test_builds_guard_script_when_x86_64_rpm_exists(self):
        with tempfile.TemporaryDirectory() as temporary:
            tree = Path(temporary)
            rpm = tree / "rpm/x86_64/sofka-1.2.3-1.x86_64.rpm"
            rpm.parent.mkdir(parents=True)
            rpm.write_bytes(b"rpm")
            snippet = repos.opensuse_guard(tree, "1.2.3", "http://127.0.0.1:8000/repo")
        self.assertIn("http://127.0.0.1:8000/repo/rpm/$(uname -m)/sofka-1.2.3-1.$(uname -m).rpm", snippet)
        self.assertIn("Skipping zypper: sofka 1.2.3", snippet)

    def test_raises_clear_value_error_when_x86_64_rpm_is_missing(self):
        with tempfile.TemporaryDirectory() as temporary:
            tree = Path(temporary)
            with self.assertRaisesRegex(ValueError, "Missing x86_64 RPM for sofka 1.2.3"):
                repos.opensuse_guard(tree, "1.2.3", "http://127.0.0.1:8000/repo")
            (tree / "rpm/x86_64").mkdir(parents=True)
            with self.assertRaisesRegex(ValueError, "Missing x86_64 RPM for sofka 1.2.3"):
                repos.opensuse_guard(tree, "1.2.3", "http://127.0.0.1:8000/repo")


class DocumentationTest(unittest.TestCase):
    def test_documentation_shows_the_verified_snippets(self):
        text = (repos.ROOT / "docs/release-packages.md").read_text()
        for name, snippet in repos.SETUP.items():
            with self.subTest(name=name):
                self.assertTrue(snippet.format(base=repos.BASE_URL) in text, name)

    def test_readme_shows_the_verified_apt_and_dnf_snippets(self):
        text = (repos.ROOT / "README.md").read_text()
        for name in ("apt", "dnf"):
            with self.subTest(name=name):
                self.assertTrue(repos.SETUP[name].format(base=repos.BASE_URL) in text, name)


if __name__ == "__main__":
    unittest.main()

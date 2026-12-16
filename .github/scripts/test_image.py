"""Offline checks. No network, real credentials, client processes or registry."""

import hashlib
import io
import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest.mock import patch

import image


TAG = "v0.2.0"
SHA = "a" * 40
FILES = [f"atask-{TAG}-{cpu}-unknown-linux-gnu.{suffix}"
         for cpu in ("x86_64", "aarch64") for suffix in ("tar.gz", "sha256")]
INDEX = json.dumps({
    "mediaType": image.INDEX,
    "manifests": [{"platform": {"os": "linux", "architecture": arch}}
                  for arch in ("amd64", "arm64")],
}).encode()


def published(tag=TAG, **changes):
    item = dict(id=7, tag_name=tag, draft=False, prerelease=False,
                published_at="2026-12-16T00:00:00Z",
                assets=[dict(name=name, state="uploaded", id=i)
                        for i, name in enumerate(FILES, 1)])
    return {**item, **changes}


class ImageTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.addCleanup(os.chdir, os.getcwd())
        os.chdir(tmp.name)
        self.mock(patch("sys.stdout", new=io.StringIO()))
        self.mock(patch.dict(os.environ, {"GITHUB_OUTPUT": "proof", "GH_TOKEN": "fake",
                                          "GITHUB_ACTOR": "test"}, clear=True))
        self.api = self.mock(patch.object(image, "api"))
        self.api.side_effect = self.github
        self.registry = self.mock(patch.object(image, "registry"))
        self.registry.side_effect = self.ghcr
        self.client = self.mock(patch.object(subprocess, "run"))
        self.inspect = self.mock(patch.object(subprocess, "check_output", return_value=INDEX))
        self.release = published()
        self.pages = [[self.release]]
        self.refs = {}
        self.puts = []

    def mock(self, context):
        self.addCleanup(context.stop)
        return context.start()

    def github(self, path, *flags, missing_ok=False):
        if path == "git/matching-refs/tags/v":
            self.assertEqual(flags, ("--paginate", "--slurp"))
            return [[{"ref": "refs/tags/" + r["tag_name"]} for r in page] for page in self.pages]
        if missing_ok:
            for page in self.pages:
                for item in page:
                    if path == "releases/tags/" + item["tag_name"]:
                        return item
            self.fail("Unexpected release lookup")
        if path == f"releases/tags/{TAG}":
            return self.release
        if path == f"commits/refs/tags/{TAG}":
            return {"sha": SHA}
        self.fail("Unexpected API request")

    def ghcr(self, method, path, auth, body=None, headers=None):
        if path.startswith("/token?"):
            return 200, b'{"token":"fake"}'
        ref = path.split("/")[-1]
        if method == "PUT":
            self.assertEqual(headers["Content-Type"], image.INDEX)
            if ref != "latest":
                self.assertEqual(headers["If-None-Match"], "*")
                self.assertNotIn(ref, self.refs)
            self.puts.append(ref)
            self.refs[ref] = body
            return 201, b""
        if ref in self.refs:
            return 200, self.refs[ref]
        return 404, b'{"errors":[{"code":"MANIFEST_UNKNOWN"}]}'

    def test_unpublished_draft_prerelease_and_untrusted_input(self):
        for tag in ["main", "v01.2.0", "v0.2.0-rc.1", "v0.2.0\n", "../../etc"]:
            with self.assertRaises(SystemExit):
                image.verify(tag)
        self.api.assert_not_called()
        for changes in [dict(draft=True), dict(prerelease=True), dict(published_at=None),
                        dict(published_at=[1]), dict(published_at="not a timestamp"),
                        dict(tag_name="v9.0.0"), dict(assets=[])]:
            self.release = published(**changes)
            with self.assertRaises(SystemExit):
                image.verify(TAG)
        self.api.side_effect = subprocess.CalledProcessError(1, "gh")
        with self.assertRaises(subprocess.CalledProcessError):
            image.verify(TAG)
        self.client.assert_not_called()
        self.registry.assert_not_called()

    def test_provenance_and_checksum_are_required_for_both_archives(self):
        Path("dist").mkdir()
        for archive, sidecar in zip(FILES[::2], FILES[1::2]):
            Path("dist", archive).write_bytes(b"archive")
            checksum = hashlib.sha256(b"archive").hexdigest()
            Path("dist", sidecar).write_text(f"{checksum}  {archive}\n")
        self.client.side_effect = [None, None, subprocess.CalledProcessError(1, "gh")]
        with self.assertRaises(subprocess.CalledProcessError):
            image.verify(TAG)
        for call, archive in zip(self.client.call_args_list[1:], FILES[::2]):
            cmd = call.args[0]
            self.assertEqual(cmd[:4], ["gh", "attestation", "verify", f"dist/{archive}"])
            self.assertEqual(cmd[cmd.index("--source-ref") + 1], f"refs/tags/{TAG}")
            self.assertEqual(cmd[cmd.index("--source-digest") + 1], SHA)
            self.assertTrue(cmd[cmd.index("--signer-workflow") + 1].endswith("/release.yml"))
        self.client.side_effect = None
        self.assertFalse(Path("proof").exists())
        image.verify(TAG)
        stamp = image.release(TAG)[1]
        self.assertEqual(Path("proof").read_text(), f"tag={TAG}\nrevision={SHA}\nstamp={stamp}\n")
        Path("proof").unlink()
        Path("dist", FILES[2]).write_bytes(b"changed")
        with self.assertRaisesRegex(SystemExit, "checksum"):
            image.verify(TAG)
        self.assertFalse(Path("proof").exists())
        self.registry.assert_not_called()

    def test_moved_tag_or_replaced_asset_blocks_upload(self):
        os.environ["EXPECTED_SHA"] = "b" * 40
        with self.assertRaisesRegex(SystemExit, "moved"):
            image.verify(TAG)
        del os.environ["EXPECTED_SHA"]
        os.environ["RELEASE_STAMP"] = image.release(TAG)[1]
        self.release["assets"][0]["id"] += 10
        with self.assertRaisesRegex(SystemExit, "changed"):
            image.stage(TAG)
        self.registry.assert_not_called()
        self.client.assert_not_called()

    def test_registry_error_is_not_absence(self):
        for status, body in [(401, b""), (403, b""), (500, b""),
                             (404, b'{"errors":[{"code":"DENIED"}]}')]:
            self.registry.side_effect = [(status, body)]
            with self.assertRaises(SystemExit):
                image.manifest("fake", "0.2.0")
        self.client.assert_not_called()

    def stage(self):
        os.environ["RELEASE_STAMP"] = image.release(TAG)[1]
        image.stage(TAG)
        digest = image.digest(INDEX)
        self.assertEqual(Path("proof").read_text(), f"digest={digest}\n")
        self.assertEqual(self.client.call_args.args[0],
                         ["skopeo", "copy", "--all", "--preserve-digests",
                          "oci-archive:atask.oci.tar", f"docker://{image.IMAGE}@{digest}"])
        os.environ["DIGEST"] = digest
        self.refs[digest] = INDEX
        self.assertFalse(self.puts)

    def test_tag_once_and_skip_the_second_trigger(self):
        self.stage()
        self.pages += [[published("v0.1.99"), published("v1.0.0", prerelease=True),
                        published("v2.0.0", draft=True)]]
        image.publish(TAG)
        self.assertEqual(self.puts, ["0.2.0", "latest"])
        self.assertEqual(self.refs["0.2.0"], self.refs["latest"])
        self.client.reset_mock()
        Path("proof").write_text("")
        image.stage(TAG)
        self.client.assert_not_called()
        self.assertEqual(Path("proof").read_text(), "")
        self.assertEqual(self.puts, ["0.2.0", "latest"])

    def test_backfill_does_not_move_latest(self):
        self.stage()
        self.pages.append([published("v0.10.0")])
        self.refs["latest"] = b"higher"
        image.publish(TAG)
        self.assertEqual(self.puts, ["0.2.0"])
        self.assertEqual(self.refs["latest"], b"higher")

    def test_release_listing_omits_a_published_tag(self):
        # The hosted runner saw only v0.1.0 in the list, but the v0.2.0
        # endpoint confirmed a stable release in the same job.
        self.pages = [[published("v0.1.0")], [self.release]]

        def stale_list(path, *flags, **kwargs):
            if path == "releases?per_page=100":
                return self.pages[:1]
            return self.github(path, *flags, **kwargs)

        self.api.side_effect = stale_list
        self.stage()
        image.publish(TAG)
        self.assertEqual(self.puts, ["0.2.0", "latest"])
        self.assertFalse(image.highest("v0.1.0"))
        self.assertNotIn("releases?per_page=100", [call.args[0] for call in self.api.call_args_list])

    def test_only_stable_tag_names_with_published_releases_count(self):
        self.pages.append([published("v1.0.0", draft=True, published_at=None),
                           published("v2.0.0", prerelease=True),
                           published("v3.0.0-rc.1"), published("v04.0.0"), published("v5.0.0/path")])
        self.assertTrue(image.highest(TAG))
        lookups = [call.args[0] for call in self.api.call_args_list]
        self.assertEqual(lookups, ["git/matching-refs/tags/v", "releases/tags/v0.2.0",
                                   "releases/tags/v1.0.0", "releases/tags/v2.0.0"])

    def test_missing_target_reports_only_confirmed_names(self):
        self.stage()
        self.pages = [[published("v0.1.0", body="private details"), published("v3.0.0", draft=True)]]
        with self.assertRaises(SystemExit) as result:
            image.publish(TAG)
        self.assertIn("Confirmed stable tags: v0.1.0", str(result.exception))
        self.assertNotIn("v3.0.0", str(result.exception))
        self.assertNotIn("private details", str(result.exception))
        self.assertFalse(self.puts)

    def test_invalid_higher_publication_time_prevents_tagging(self):
        self.stage()
        for timestamp in ([], {}, False, 0, None, [1], True, "", " ", "private details",
                          "2026-02-30T00:00:00Z", "2026-12-16T00:00:00"):
            with self.subTest(timestamp=timestamp):
                self.refs = {os.environ["DIGEST"]: INDEX, "latest": b"higher"}
                self.puts.clear()
                self.pages = [[self.release, published("v0.3.0", published_at=timestamp)]]
                with self.assertRaisesRegex(SystemExit, "Confirmed stable tags: v0.2.0") as result:
                    image.publish(TAG)
                self.assertIn("published_at", str(result.exception))
                self.assertNotIn("private details", str(result.exception))
                self.assertFalse(self.puts)
                self.assertEqual(self.refs["latest"], b"higher")

    def test_uncertain_higher_release_blocks_all_writes(self):
        self.stage()
        self.pages.append([published("v0.3.0", draft=None)])
        with self.assertRaisesRegex(SystemExit, "Confirmed stable tags: v0.2.0"):
            image.publish(TAG)
        self.assertFalse(self.puts)

        def unavailable(path, *flags, **kwargs):
            if path == "releases/tags/v0.3.0":
                raise subprocess.CalledProcessError(1, "gh")
            return self.github(path, *flags, **kwargs)

        self.api.side_effect = unavailable
        with self.assertRaisesRegex(SystemExit, "Confirmed stable tags: v0.2.0"):
            image.publish(TAG)
        self.assertFalse(self.puts)

    def test_missing_latest_never_overwrites_existing_version(self):
        os.environ["RELEASE_STAMP"] = image.release(TAG)[1]
        self.refs["0.2.0"] = b"existing"
        with self.assertRaisesRegex(SystemExit, "latest"):
            image.stage(TAG)
        self.client.assert_not_called()
        self.assertFalse(self.puts)

    def test_withdrawn_release_or_failed_listing_prevents_tagging(self):
        self.stage()
        self.release["draft"] = True
        with self.assertRaisesRegex(SystemExit, "published stable"):
            image.publish(TAG)
        self.release["draft"] = False
        self.pages = [[]]
        with self.assertRaisesRegex(SystemExit, "disappeared"):
            image.publish(TAG)
        self.assertFalse(self.puts)

    def test_failed_conditional_write_never_retries_or_promotes(self):
        self.stage()

        def refuse_write(method, *args, **kwargs):
            if method == "PUT":
                self.puts.append(args[0].split("/")[-1])
                return 412, b""
            return self.ghcr(method, *args, **kwargs)

        self.registry.side_effect = refuse_write
        with self.assertRaisesRegex(SystemExit, "412"):
            image.publish(TAG)
        self.assertEqual(self.puts, ["0.2.0"])

    def test_concurrent_tag_and_wrong_index_are_refused(self):
        self.stage()
        self.refs[os.environ["DIGEST"]] = b"other"
        with self.assertRaisesRegex(SystemExit, "attested digest"):
            image.publish(TAG)
        self.refs[os.environ["DIGEST"]] = INDEX
        self.refs["0.2.0"] = b"other"
        with self.assertRaisesRegex(SystemExit, "overwrite"):
            image.publish(TAG)
        self.assertFalse(self.puts)

    def test_one_platform_is_not_publishable(self):
        os.environ["RELEASE_STAMP"] = image.release(TAG)[1]
        partial = json.loads(INDEX)
        partial["manifests"].pop()
        self.inspect.return_value = json.dumps(partial).encode()
        with self.assertRaisesRegex(SystemExit, "two smoke-tested"):
            image.stage(TAG)
        self.client.assert_not_called()


class ReleaseLookupTest(unittest.TestCase):
    @patch("subprocess.check_output")
    def test_only_http_404_skips_a_candidate(self, request):
        refs = [[{"ref": "refs/tags/v0.2.0"}, {"ref": "refs/tags/v1.0.0"}]]
        confirmed = b"HTTP/2.0 200 OK\r\n\r\n" + json.dumps(published()).encode()
        for status in [404, 403, 429, 500, None]:
            with self.subTest(status=status):
                response = f"HTTP/2.0 {status} Error\r\n\r\n".encode() if status else b""
                failure = subprocess.CalledProcessError(1, "gh", output=response + b"private 404 details")
                request.side_effect = [json.dumps(refs).encode(), confirmed, failure]
                if status == 404:
                    self.assertTrue(image.highest(TAG))
                else:
                    with self.assertRaises(SystemExit) as result:
                        image.highest(TAG)
                    self.assertIn("Confirmed stable tags: v0.2.0", str(result.exception))
                    self.assertNotIn("private", str(result.exception))
                self.assertIn("--include", request.call_args.args[0])


if __name__ == "__main__":
    unittest.main()

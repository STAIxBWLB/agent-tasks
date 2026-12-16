"""Release and registry checks for the atask image workflow (stdlib only)."""

import base64
from datetime import datetime
import hashlib
import http.client
import json
import os
from pathlib import Path
import re
import subprocess
import sys

STABLE = re.compile(r"v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)")
INDEX = "application/vnd.oci.image.index.v1+json"
# An existing single-platform or Docker-format tag also blocks publication.
ACCEPT = ", ".join([INDEX, "application/vnd.oci.image.manifest.v1+json",
                    "application/vnd.docker.distribution.manifest.list.v2+json",
                    "application/vnd.docker.distribution.manifest.v2+json"])
REPO = "STAIxBWLB/agent-tasks"
PACKAGE = "staixbwlb/atask"
IMAGE = f"ghcr.io/{PACKAGE}"


def require(condition, message):
    if not condition:
        raise SystemExit(message)


def output(name, value):
    with open(os.environ["GITHUB_OUTPUT"], "a", encoding="utf-8") as stream:
        print(f"{name}={value}", file=stream)


def api(path, *options, missing_ok=False):
    command = ["gh", "api", f"repos/{REPO}/{path}", *options]
    if missing_ok:
        command.append("--include")
    try:
        raw = subprocess.check_output(command, stderr=subprocess.PIPE)
    except subprocess.CalledProcessError as error:
        # Only the HTTP status line can establish absence, never an error message.
        if missing_ok and re.match(rb"HTTP/\S+ 404\b", error.output or b""):
            return None
        raise
    if missing_ok:
        headers, raw = re.split(rb"\r?\n\r?\n", raw, maxsplit=1)
        if not re.match(rb"HTTP/\S+ 200\b", headers):
            raise ValueError("Unexpected release response")
    data = json.loads(raw)
    if missing_ok and not isinstance(data, dict):
        raise ValueError("Expected a release object")
    return data


def stable(release):
    if release["draft"] is not False or release["prerelease"] is not False:
        return False
    # Skipping an uncertain publication could promote an older release.
    timestamp = release.get("published_at")
    if not isinstance(timestamp, str) or len(timestamp) != 20:
        raise ValueError("Invalid published_at")
    datetime.strptime(timestamp, "%Y-%m-%dT%H:%M:%SZ")
    return bool(STABLE.fullmatch(release["tag_name"]))


def release(tag):
    require(STABLE.fullmatch(tag) and len(tag) <= 129, "Expected a stable vX.Y.Z tag")
    data = api(f"releases/tags/{tag}")
    try:
        require(data["tag_name"] == tag and stable(data), "Expected a published stable release")
    except ValueError:
        raise SystemExit("Invalid published_at. Check the release's UTC publication time on GitHub") from None
    if os.getenv("EVENT_ID"):
        require(str(data["id"]) == os.environ["EVENT_ID"], "Release ID changed")
    revision = api(f"commits/refs/tags/{tag}")["sha"]
    require(re.fullmatch("[0-9a-f]{40}", revision), "Invalid release commit")
    if os.getenv("EXPECTED_SHA"):
        require(revision == os.environ["EXPECTED_SHA"], "Release tag moved")
    # Tag names alone do not identify a release or an uploaded asset.
    assets = {a["name"]: a["id"] for a in data["assets"] if a["state"] == "uploaded"}
    names = [f"atask-{tag}-{cpu}-unknown-linux-gnu.{suffix}"
             for cpu in ("x86_64", "aarch64") for suffix in ("tar.gz", "sha256")]
    require(all(name in assets for name in names), "Missing Linux archive or checksum")
    identity = [tag, data["id"], revision, [assets[name] for name in names]]
    stamp = hashlib.sha256(json.dumps(identity).encode()).hexdigest()
    return revision, stamp, names


def verify(tag):
    revision, stamp, names = release(tag)
    patterns = [arg for name in names for arg in ("--pattern", name)]
    subprocess.run(["gh", "release", "download", tag, "--repo", REPO, "--dir", "dist",
                    *patterns], check=True)
    for archive, sidecar in zip(names[::2], names[1::2]):
        path = Path("dist", archive)
        digest = hashlib.sha256(path.read_bytes()).hexdigest()
        require(Path("dist", sidecar).read_bytes() == f"{digest}  {archive}\n".encode(),
                f"Invalid checksum for {archive}")
        subprocess.run(["gh", "attestation", "verify", str(path), "--repo", REPO,
                        "--signer-workflow", f"{REPO}/.github/workflows/release.yml",
                        "--source-ref", f"refs/tags/{tag}", "--source-digest", revision,
                        "--deny-self-hosted-runners"], check=True)
    output("tag", tag)
    output("revision", revision)
    output("stamp", stamp)


def version_tags():
    for page in api("git/matching-refs/tags/v", "--paginate", "--slurp"):
        if not isinstance(page, list):
            raise ValueError("Expected tag references")
        for item in page:
            ref = item["ref"]
            if not isinstance(ref, str) or not ref.startswith("refs/tags/"):
                raise ValueError("Invalid tag reference")
            candidate = ref.removeprefix("refs/tags/")
            if STABLE.fullmatch(candidate):
                yield candidate


def highest(tag):
    # The release list can omit a published release visible by its tag.
    tags = []
    try:
        for candidate in version_tags():
            data = api(f"releases/tags/{candidate}", missing_ok=True)
            if data is None:
                continue
            if (data["tag_name"] != candidate or not isinstance(data["draft"], bool)
                    or not isinstance(data["prerelease"], bool)):
                raise ValueError("Invalid release identity or state")
            if stable(data):
                tags.append(candidate)
    except (subprocess.CalledProcessError, OSError, ValueError, TypeError, KeyError):
        raise SystemExit("Cannot confirm release versions. Check tag refs, release access and published_at. "
                         f"Confirmed stable tags: {', '.join(tags) or '(none)'}") from None
    require(tag in tags, "Release disappeared from the published versions. Check the tag and release. "
            f"Confirmed stable tags: {', '.join(tags) or '(none)'}")
    return tag == max(tags, key=lambda t: tuple(map(int, t[1:].split("."))))


def registry(method, path, authorization, body=None, headers=None):
    connection = http.client.HTTPSConnection("ghcr.io", timeout=30)
    try:
        connection.request(method, path, body, {"Authorization": authorization, **(headers or {})})
        response = connection.getresponse()
        return response.status, response.read()
    finally:
        connection.close()


def token():
    credentials = f"{os.environ['GITHUB_ACTOR']}:{os.environ['GH_TOKEN']}".encode()
    status, data = registry("GET", f"/token?service=ghcr.io&scope=repository:{PACKAGE}:pull,push",
                            "Basic " + base64.b64encode(credentials).decode())
    require(status == 200, f"GHCR authorization failed (HTTP {status}). Check package access")
    return "Bearer " + json.loads(data)["token"]


def manifest(auth, ref):
    status, body = registry("GET", f"/v2/{PACKAGE}/manifests/{ref}", auth,
                            headers={"Accept": ACCEPT})
    if status == 200:
        return body
    # Never interpret a transport error, denied access or HTML 404 as permission to write.
    if status == 404:
        errors = json.loads(body).get("errors")
        if errors and all(e["code"] in ("MANIFEST_UNKNOWN", "NAME_UNKNOWN") for e in errors):
            return None
    raise SystemExit(f"Cannot check GHCR reference {ref} (HTTP {status}). Inspect package access")


def digest(raw):
    return "sha256:" + hashlib.sha256(raw).hexdigest()


def stage(tag):
    require(release(tag)[1] == os.environ["RELEASE_STAMP"], "Release changed after verification")
    auth = token()
    current = manifest(auth, tag[1:])
    if current is not None:
        print(f"::notice::{IMAGE}:{tag[1:]} already exists. Skipping publication.")
        if highest(tag) and manifest(auth, "latest") != current:
            raise SystemExit("Existing highest version differs from latest. Check both digests and provenance")
        return
    # Stage by digest so an attestation failure cannot leave an unverified version tag.
    source = "oci-archive:atask.oci.tar"
    raw = subprocess.check_output(["skopeo", "inspect", "--raw", source])
    index = json.loads(raw)
    platforms = [(m["platform"]["os"], m["platform"]["architecture"]) for m in index["manifests"]]
    require(index["mediaType"] == INDEX and sorted(platforms) == [("linux", "amd64"), ("linux", "arm64")],
            "Expected exactly the two smoke-tested Linux platforms")
    subject = digest(raw)
    subprocess.run(["skopeo", "copy", "--all", "--preserve-digests", source,
                    f"docker://{IMAGE}@{subject}"], check=True)
    output("digest", subject)


def put_tag(auth, ref, raw):
    headers = {"Content-Type": INDEX}
    if ref != "latest":
        headers["If-None-Match"] = "*"
    status, _ = registry("PUT", f"/v2/{PACKAGE}/manifests/{ref}", auth, raw, headers)
    require(status == 201 and manifest(auth, ref) == raw,
            f"Unconfirmed {IMAGE}:{ref} (HTTP {status}). Inspect it before retrying")


def publish(tag):
    require(release(tag)[1] == os.environ["RELEASE_STAMP"], "Release changed during staging")
    auth = token()
    subject = os.environ["DIGEST"]
    require(re.fullmatch("sha256:[0-9a-f]{64}", subject), "Invalid image digest")
    raw = manifest(auth, subject)
    require(raw and digest(raw) == subject, "Registry index differs from the attested digest")
    version = tag[1:]
    promote = highest(tag)
    require(manifest(auth, version) is None, "Version appeared during staging. Refusing to overwrite it")
    put_tag(auth, version, raw)
    if promote:
        put_tag(auth, "latest", raw)
    print(f"Published {IMAGE}:{version} at {subject}")


if __name__ == "__main__":
    phase = sys.argv[1]
    try:
        require(os.environ["GITHUB_REPOSITORY"].lower() == REPO.lower(), "Unexpected repository")
        {"verify": verify, "stage": stage, "tag": publish}[phase](os.environ["TAG"])
    except (SystemExit, subprocess.CalledProcessError, OSError, http.client.HTTPException,
            ValueError, KeyError) as error:
        guidance = {
            "verify": "Check the published vX.Y.Z release, Linux assets and release.yml attestations.",
            "stage": "Compare the published assets and tested OCI platforms, then check GHCR package access.",
            "tag": "Compare the release and GHCR digests with the signed index before retrying.",
        }
        sys.exit(f"Image {phase} failed: {error}. {guidance[phase]}")

# Releasing atask

## Rehearse without publishing

Keep the workspace version in `Cargo.toml`, `Cargo.lock` and the version in
[`release/manifest.json`](../release/manifest.json) together. Run
`cargo test --locked --test manifest` to compare the CLI response with the
file from an empty staging directory.

Start a [Release](../.github/workflows/release.yml) dry run from the
repository checkout. Replace `main` with the candidate branch to test it.

```sh
gh workflow run release.yml --ref main
```

Manual runs have read-only repository access and skip attestations and
publication even when started on a tag. Check the run's commit, five native
builds and `package` result.
Windows builds and probes `atask.exe` on `x86_64-pc-windows-msvc`. Each Unix
job also unpacks its archive and runs the staged binary again.

Download the combined workflow artifact into an empty directory. Use the
run ID from the Actions URL and the version from the tested commit.

```sh
tag="v$(jq -er .version release/manifest.json)"
gh run download "$RUN_ID" --name "atask-$tag" --dir dist
(cd dist && shasum -a 256 -c ./*.sha256)
cmp release/manifest.json dist/manifest.json
```

Expect four `OK` lines. If a check fails, discard that download and check
the run and version before using the files.

## Linux container rehearsal

Manual runs also produce an `atask-v<version>-oci` workflow artifact. It
contains `atask.oci.tar` and `atask.oci.tar.sha256`. The image stays in
Actions. Neither the manual run nor a tag push publishes it to a registry.

The `container` job checks the two Linux archive checksums and extracts
`atask` and `LICENSE` into separate `amd64/` and `arm64/` directories.
These directories are the entire build context for [Containerfile](../Containerfile).
Buildx copies the matching binary and license into a pinned distroless
runtime for each platform. No Rust toolchain or application source is
needed. The two `container-smoke` jobs load the same OCI archive on native
Linux runners, check the architecture and user, run `--version` and read
one synthetic task with networking disabled.

To try a successful run on a Linux host with Docker and Skopeo, use an
empty directory and set `RUN_ID` and `tag` as above. Run these commands
from the checkout so that `gh` selects this repository.

```sh
gh run download "$RUN_ID" --name "atask-$tag-oci" --dir image
(cd image && sha256sum -c atask.oci.tar.sha256)
skopeo copy --format v2s2 oci-archive:image/atask.oci.tar docker-daemon:atask:smoke
docker run --rm --pull never --network none --read-only atask:smoke --version
```

The entrypoint is `atask`, running as UID/GID 65532 in `/workspace`.
For a read-only example, create a disposable fixture readable by that user.

```sh
fixture=$(mktemp -d)
mkdir -p "$fixture/.maru" "$fixture/tasks/active"
printf '%s\n' '---' 'taskId: smoke-1' 'title: Pack' 'status: active' '---' > "$fixture/tasks/active/demo.md"
chmod -R a+rX "$fixture"
docker run --rm --pull never --network none --read-only \
  --volume "$fixture:/workspace:ro" atask:smoke show tasks/active/demo.md
```

The result should identify task `smoke-1` with title `Pack` and status
`active`. Delete the disposable fixture when finished.

## Suite assets

The artifact contains `manifest.json` and four pairs named
`atask-v<version>-<target>.tar.gz` and `atask-v<version>-<target>.sha256`.
Each sidecar has one line with the 64-digit SHA-256, two spaces and the
archive basename including `.tar.gz`.

| System | arm64 | x86_64 |
| --- | --- | --- |
| macOS | `aarch64-apple-darwin` | `x86_64-apple-darwin` |
| Linux (glibc 2.34 or later) | `aarch64-unknown-linux-gnu` | `x86_64-unknown-linux-gnu` |

Both native Linux jobs use checksum-pinned cargo-zigbuild 0.23.4 and Zig
0.16.0 in a temporary environment. The target suffix `.2.34` selects the
glibc baseline independently of the runner's system libraries. Before
packaging, `objdump -T` checks the staged binary and reports every symbol
that requires a newer glibc, including weak references. The jobs then run
the extracted binary's manifest command in a network-isolated glibc 2.34
container and compare it with the native output.

The asset names follow the `alean` entry in Suite's `catalog/v1.toml` and
the installer in `crates/suite-catalog/src/release.rs`. Each archive contains
exactly two regular files at the root, executable `atask` and `LICENSE`.
`manifest.json` ships separately.

During staging, Suite's `crates/suite-catalog/src/store.rs` runs
`./atask manifest --json` and checks the version against the requested
release. The command needs no workspace. Its output matches the standalone
manifest and Suite's `contracts/tool-manifest-v1.schema.json`. The current
source declares `atask mcp` as a per-workspace server and lists each tool
with its read-only flag. v0.2.0 is the first release whose manifest declares
it; the v0.1.0 manifest predates MCP.
The same binary serves both interfaces. Suite owns catalog registration
and activation.

## Publish an approved version

1. Verify that the dry run and the `Rust` push workflow passed for the
   intended commit on `main`. Obtain explicit approval for that commit and
   version before creating or pushing a tag.
2. From that checkout, create a new annotated tag named `v` followed by the
   exact manifest version. Push only that tag to `origin`. The tag push
   triggers publication. Never move an existing release tag.
3. Check the Release run. It requires successful main CI at the tagged
   commit, rebuilds the five targets and validates the four archive pairs.
   Only a new matching tag push can attest the four archives, upload a draft
   and publish it after a byte comparison and tag check. Prerelease versions
   are marked as such.
   After the publish request, the workflow checks the same release ID, tag,
   draft flag and publication timestamp even if the response was lost.
   It does not repeat an uncertain write.
   If the tag now points to another commit, the workflow attempts to return
   that release to draft and verifies the result. A failed tag lookup leaves
   the confirmed public release unchanged. If the run fails, inspect the
   release ID and compare the tag with the approved commit before taking
   action. A rerun refuses to replace an existing release or draft.
4. Download the assets from the release into a fresh directory and rerun
   the checks against the approved checkout. Verify each archive's build
   provenance against this repository's Release workflow.

```sh
tag="v$(jq -er .version release/manifest.json)"
gh release download "$tag" --dir published
(cd published && shasum -a 256 -c ./*.sha256)
cmp release/manifest.json published/manifest.json
for archive in published/*.tar.gz; do
  gh attestation verify "$archive" --repo STAIxBWLB/agent-tasks \
    --signer-workflow STAIxBWLB/agent-tasks/.github/workflows/release.yml \
    --source-ref "refs/tags/$tag"
done
```

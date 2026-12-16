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

## Suite assets

The artifact contains `manifest.json` and four pairs named
`atask-v<version>-<target>.tar.gz` and `atask-v<version>-<target>.sha256`.
Each sidecar has one line with the 64-digit SHA-256, two spaces and the
archive basename including `.tar.gz`.

| System | arm64 | x86_64 |
| --- | --- | --- |
| macOS | `aarch64-apple-darwin` | `x86_64-apple-darwin` |
| Linux (glibc 2.34 or later) | `aarch64-unknown-linux-gnu` | `x86_64-unknown-linux-gnu` |

Both Linux jobs also run the extracted binary's manifest command in a
network-isolated glibc 2.34 container and compare it with the native output.

The asset names follow the `alean` entry in Suite's `catalog/v1.toml` and
the installer in `crates/suite-catalog/src/release.rs`. Each archive contains
exactly two regular files at the root, executable `atask` and `LICENSE`.
`manifest.json` ships separately.

During staging, Suite's `crates/suite-catalog/src/store.rs` runs
`./atask manifest --json` and checks the version against the requested
release. The command needs no workspace. Its output matches the standalone
manifest and Suite's `contracts/tool-manifest-v1.schema.json`. It declares
only the tool name and version. Suite owns catalog registration and activation.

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

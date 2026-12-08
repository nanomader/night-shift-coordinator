# Releasing NSC

1. On `main`, update the package version in `Cargo.toml` and `Cargo.lock`.
   Confirm that the proposed tag is available and the intended changes are committed.
2. Run the tests and install the CLI from source. Check that the installed
   version matches the release and that the help lists both `run` and `debug`.

   ```sh
   cargo fmt --check
   cargo test --locked
   install_root=$(mktemp -d)
   cargo install --path . --locked --root "$install_root"
   "$install_root/bin/nsc" --version
   "$install_root/bin/nsc" --help
   ```

3. Push the release commit and confirm CI passes on macOS and Ubuntu. Tag that
   commit. Set `tag` to the version being released in the commands below.

   ```sh
   tag=v0.2.0
   git tag "$tag"
   git push origin "$tag"
   ```

4. Download the public source archive and calculate its SHA256.

   ```sh
   archive="$install_root/$tag.tar.gz"
   curl --fail --location "https://github.com/nanomader/night-shift-coordinator/archive/refs/tags/$tag.tar.gz" --output "$archive"
   shasum -a 256 "$archive"
   ```

5. Update the source URL and checksum in the [tap formula](https://github.com/nanomader/homebrew-tap/blob/main/Formula/night-shift-coordinator.rb).
   Commit and push the formula to the tap before publishing the GitHub release.
6. Publish the release with notes covering operator visible changes.

   ```sh
   gh release create "$tag" --verify-tag --title "$tag" --notes-file release-notes.md
   ```

7. Check the **Homebrew release** workflow for the published tag. It installs
   from the public tap on macOS and Linux, runs the formula test, and compares
   the installed version with the release tag. Remove the temporary installation
   directory after verification.

For installation and upgrade commands, see [Homebrew distribution](docs/homebrew-tap.md).

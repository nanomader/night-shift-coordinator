# Homebrew distribution

Install the formula from the public tap on macOS or Linux.

```sh
brew install nanomader/tap/night-shift-coordinator
nsc --version
nsc --help
```

Homebrew builds the `nsc` executable from the tagged GitHub source archive using
the dependencies pinned in `Cargo.lock`. To run tasks, configure Git and Codex
CLI with App Server support. The default worker prompt also needs GitHub access
for pull requests, review and merge.

To update an existing installation, run the following commands.

```sh
brew update
brew upgrade nanomader/tap/night-shift-coordinator
```

The tap stores the source URL, SHA256 checksum and installation test in
[the Homebrew formula](https://github.com/nanomader/homebrew-tap/blob/main/Formula/night-shift-coordinator.rb).
For the publication steps, see [Releasing NSC](../RELEASING.md).

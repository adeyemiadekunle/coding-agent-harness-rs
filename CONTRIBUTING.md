# Contributing to Kestrel

## Build and test

```bash
cargo build --release                                # target/release/kestrel
cargo test --workspace                               # needs no network and no API keys
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
node --test sdks/node/test/sdk.test.mjs
PYTHONPATH=sdks/python/src python3 -m unittest discover -s sdks/python/tests
node --test editors/vscode/test/chat.test.js
```

Kestrel compiles with Rust 1.91 or newer. The tests of the SDKs and the VS Code extension use the program in `target`, so build it first. `kestrel demo` shows a whole turn without a model.

## Where things are

| Path | What it does |
|---|---|
| [src/agent.rs](src/agent.rs) | The agent: its steps, events, retries and subagents |
| [src/llm/](src/llm/mod.rs) | Providers, and what each model can do |
| [src/tools/](src/tools/mod.rs) | The tools, and the gate that every call goes through |
| [src/codemode/](src/codemode/mod.rs) | Scripts (`code_execute`) and the search for tools |
| [src/policy.rs](src/policy.rs), [src/sandbox.rs](src/sandbox.rs), [src/trust.rs](src/trust.rs) | What Kestrel may do |
| [src/mcp/](src/mcp/mod.rs), [src/skills.rs](src/skills.rs), [src/plugins.rs](src/plugins.rs) | Extensions |
| [src/tui.rs](src/tui.rs), [src/repl.rs](src/repl.rs), [src/server.rs](src/server.rs) | The ways to use it |
| [skills/](skills) | The skills that come with Kestrel |
| [crates/](crates) | The portable core, the Rust SDK and WebAssembly |
| [examples/wasm-vite/](examples/wasm-vite) | Kestrel as a page in the browser |
| [sdks/](sdks) | The Node.js and Python SDKs |
| [editors/vscode/](editors/vscode) | The extension for VS Code. [test/editor.js](editors/vscode/test/editor.js) tries it in a real one |

## Measure

```bash
kestrel bench --assert-budgets                               # speed and memory
kestrel eval --suite real-repo --models mock://eval-solver   # without a model
kestrel eval --suite polyglot --models gemini/gemini-4-neon  # harder tasks, with a real one
kestrel eval --suite long --models gemini/gemini-4-neon      # long and unusual work, see below
```

The tasks of `long` are in [evals/long](evals/long). They cover what the others leave out: a long conversation that is compacted, going on after a restart, a rule from an earlier session, work that subagents can share, a very long file, a program in the background, and a question that needs no change.

To see whether a change makes Kestrel better, run the same tasks with the version before and the one after it. A model does not answer the same way twice, so repeat each task:

```bash
git switch main && cargo build --release
./target/release/kestrel eval --suite all --models <model> --repeat 5 --json > before.json
git switch my-change && cargo build --release
./target/release/kestrel eval --suite all --models <model> --repeat 5 --compare before.json
```

It says `better`, `worse` or `no clear difference`, and how often chance alone would make such a difference. A run scores by the share of the checks it passes, so work that is almost right counts for more than none. Time, tokens, cost and steps are compared too. Many runs are needed to show a small difference, and `--jobs 4` does four at a time. Use the same number for both versions, as it changes the time. In the JSON, `check_output` says which checks a run failed.

## Release

1. Set the new version in every `Cargo.toml` and `package.json`, in `pyproject.toml` and in `kestrel_sdk/__init__.py`, and give the unreleased notes in [CHANGELOG.md](CHANGELOG.md) that version.
   `scripts/check-versions.sh` finds one that you missed.
   Each entry has to be under `Added`, `Changed`, `Security` or `Fixed`: the page of the release shows them the same way. `scripts/release-notes.sh vX.Y.Z` prints it.
2. After the merge, start **Cross-Platform Nightly** on `main`. It needs to pass on Windows and Linux.
3. Push the tag `vX.Y.Z`. [release.yml](.github/workflows/release.yml) builds the programs, publishes the GitHub release and updates the Homebrew formula.
4. Start **Publish Packages** ([publish.yml](.github/workflows/publish.yml)) on GitHub's Actions page with that tag. It does a trial run for crates.io, npm and PyPI unless you tick `publish`. A published version can never be replaced.
5. Measure the new program for the browser demo, as [its guide](examples/wasm-vite/README.md#version-size-and-speed) says.

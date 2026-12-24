<!-- include ../../README.md from "## Install" to "## Use it from your own programs" -->

## If something goes wrong

Start with `kestrel doctor`. It shows which settings, keys, language servers and skills Kestrel found, and where.

### "command not found: kestrel"

The install script puts the program in `~/.local/bin`. If your shell does not look there, add this line to `~/.zshrc` or `~/.bashrc`, and open a new terminal:

```bash
export PATH="$HOME/.local/bin:$PATH"
```

### "version `GLIBC_2.39' not found" on Linux

The ready-made program needs glibc 2.39, as in Ubuntu 24.04 or Debian 13, and an x86-64 processor. On older systems, and on ARM, build it with Rust:

```bash
cargo install kestrel-code --locked
```

### macOS or Windows warns about the program

The program is not signed with an Apple or Microsoft certificate, so a copy that you downloaded with a browser can cause a warning. Homebrew, the install script and `cargo install` avoid it on macOS. To check a download yourself, compare it with `SHA256SUMS.txt` on the [release page](https://github.com/adeyemiadekunle/kestrel/releases/latest).

### "no API key for …"

Save a key for that provider, or choose a model from a provider you have a key for:

```bash
kestrel auth login anthropic
```

A key in an environment variable is used first, and so is one in the `.env` of a project that you trust. If Kestrel uses the wrong one, `kestrel auth list` shows where it comes from.

### The model is slow, or does not answer

Press `Esc` to stop, then `F2` to choose another model. Free and very new models are often busy. A `--fallback-model` takes over by itself when the main one fails.

### Settings in the project's `kestrel.toml` do nothing

Settings that can start programs, change where requests go or loosen permissions stay off until you have read the file and run `kestrel trust` in that project. You need to do this again when they change.

### It changed something it should not have

`/undo` takes back the file changes of the last turn. To be asked before each change and command, use `/mode interactive`, or set `default_mode = "interactive"`.

### Still stuck?

[Open an issue](https://github.com/adeyemiadekunle/kestrel/issues) with your version (`kestrel --version`), your system, and what you saw. Leave out keys and private code.

<!-- include ../../README.md from "## Install" to "## Use it from your own programs" -->

## If something goes wrong

Start with `kestrel doctor`. It shows which settings, keys, language servers and skills Kestrel found, and where.

### "command not found: kestrel"

The install script puts the program in `~/.local/bin`. If your shell does not look there, add this line to `~/.zshrc` or `~/.bashrc`, and open a new terminal:

```bash
export PATH="$HOME/.local/bin:$PATH"
```

### "version `GLIBC_…' not found" on Linux

The ready-made programs, for x86-64 and ARM, need glibc 2.34, as in Ubuntu 22.04 or Debian 12. Kestrel 0.9.1 and older need 2.39, so update first. On older systems, and on Alpine, build it with Rust:

```bash
cargo install kestrel-code --locked
```

### macOS or Windows warns about the program

The program is not signed with an Apple or Microsoft certificate, so a copy that you downloaded with a browser can cause a warning. Homebrew, the install script and `cargo install` avoid it on macOS. To check a download yourself, compare it with `SHA256SUMS.txt` on the [release page](https://github.com/adeyemiadekunle/kestrel/releases/latest). From version 0.10.0 on, GitHub's own program also shows that a download was built from this repository:

```bash
gh attestation verify <file> --repo adeyemiadekunle/kestrel
```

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

### A command cannot find a key, or write to a folder

The sandbox hides folders with keys, such as `~/.ssh`, and lets commands write only to the project and temporary folders. On Windows, commands also do not run in your home folder itself. `sandbox_readable` and `sandbox_writable` in your own settings [allow more](#what-kestrel-may-do).

### "This session is open in another Kestrel"

So that neither overwrites the other, this one goes on with a copy of the session.

### It changed something it should not have

`/undo` takes back the file changes of the last turn. It leaves files alone that you changed after it, and says so. If a file changed while a command ran, Kestrel cannot tell whether that was the command or you. It takes the change back, names the file, and keeps a copy in `.kestrel/undone/`. `/redo` brings back what was undone last. Both also work after you close Kestrel and go on with the session, for its last 20 turns that changed files and up to 20 MB of their old contents. To be asked before each change and command, use `/mode interactive`, or set `default_mode = "interactive"`.

### Still stuck?

[Open an issue](https://github.com/adeyemiadekunle/kestrel/issues) with your version (`kestrel --version`), your system, and what you saw. Leave out keys and private code.

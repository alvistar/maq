# maq

`maq` (memory-aware queuer) is one machine-wide queue for long commands on one Mac. Coding agents,
test suites, model checkers and builds start through `maq run`. maq starts each command when the
memory it declares fits a memory budget and macOS is not under memory pressure. When pressure rises
anyway, it freezes the newest jobs. It kills one of its own jobs only at the cliff, when swap or the
memory compressor is nearly full and macOS is about to kill processes itself.

macOS on Apple Silicon only.

## Install

```sh
brew install alvistar/tap/maq
maq service install
```

`maq service install` writes a user LaunchAgent (`~/Library/LaunchAgents/maq.plist`) and starts the
daemon. The daemon runs as you, never as root, and starts again at login.

## First run

```sh
maq run --mem 6G -- cargo test
```

`--mem` declares what the command needs, in `G` or `M`. maq waits until 6 GiB fit, starts
`cargo test` in your terminal with your environment, and exits with its exit code. Every line maq
writes goes to stderr and starts with `maq:`: one line when the job waits and why, `maq: granted`
when it starts, then nothing while it runs normally.

From another terminal:

```sh
maq status
```

## Upgrade and uninstall

```sh
brew upgrade maq && maq service install     # restarts the daemon on the new binary
maq service uninstall && brew uninstall maq
```

Restarting the daemon is safe with jobs running: each `maq run` reconnects and declares its job
again.

## Documentation

- [Tutorial: your first queue](docs/tutorial-first-queue.md): two jobs, one budget, and what maq
  prints.
- [How to send agents and builds through maq](docs/how-to/send-work-through-maq.md)
- [How to choose a profile](docs/how-to/choose-a-profile.md)
- [CLI reference](docs/reference/cli.md): commands, exit codes and `maq:` lines.
- [Configuration reference](docs/reference/config.md): every `config.toml` key.
- [How maq protects memory](docs/explanation/how-maq-protects-memory.md): the pressure gate, the
  brake, the cliff, and why the profiles are what they are.

[`SPEC.md`](SPEC.md) is the full contract, wire protocol included. [`GLOSSARY.md`](GLOSSARY.md)
defines the terms these pages use.

## License

MIT, see [LICENSE](LICENSE).

# rexattach

Attach an ordinary terminal, such as Ghostty, Terminal.app, iTerm2 or kitty,
to a block in a [Rex](https://www.superlogical.com/) session. It works like
`tmux attach` does for tmux.

Rex.app is the usual way to see Rex sessions, but it doesn't run everywhere,
for example on older macOS. `rexattach` needs only the Rex server and draws
the session in whatever terminal you already use.

> An unofficial client, not affiliated with Superlogical. It speaks the Rex
> server's API, and part of that API isn't documented (see
> [How it works](#how-it-works)). A Rex update can break it.

```sh
rexattach                  # the default session, its focused block
rexattach work             # a session by label, ID, or the end of its ID
rexattach work -b logs     # a particular block
```

| Key / option | |
|---|---|
| **Ctrl-\\** | detach. `--detach-key ^Q` (or any `^X`) picks another key |
| `--no-resize` | attach without taking ownership of the block, so its size stays as another client set it |
| `-S`, `--socket PATH` | the server's unix socket. Also `REXATTACH_SOCKET` |

While attached, `rexattach` owns the block, so the remote terminal takes your
window's size and follows it when you resize. When you detach, ownership goes
back to the previous owner. If the program in the block exits, `rexattach`
exits too.

## Install

Download the archive for your platform from
[Releases](https://github.com/Clete2/rexattach/releases) and put `rexattach`
on your `PATH`:

| Platform | Archive |
|---|---|
| macOS, Apple silicon | `rexattach-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `rexattach-x86_64-apple-darwin.tar.gz` |
| Linux x86_64 (static) | `rexattach-x86_64-unknown-linux-musl.tar.gz` |
| Linux arm64 (static) | `rexattach-aarch64-unknown-linux-musl.tar.gz` |

Each archive has a `.sha256` file next to it. The macOS binaries aren't
notarized. If Gatekeeper blocks a download, clear the quarantine flag:
`xattr -d com.apple.quarantine rexattach`.

Or build from source with Rust 1.100 or newer:

```sh
cargo install --git https://github.com/Clete2/rexattach
```

## Tab completion

Completion covers the options and also **session and block names**, which
come from the running server as you type.

```sh
# fish: ~/.config/fish/config.fish
COMPLETE=fish rexattach | source

# zsh: ~/.zshrc
source <(COMPLETE=zsh rexattach)

# bash: ~/.bashrc
source <(COMPLETE=bash rexattach)
```

`-b <Tab>` completes blocks in the session already on the command line, or in
the default session if none is there yet. When the server can't be reached,
names complete to nothing after a moment instead of hanging.

## Finding the server

`rexattach` chooses a server the way `rex` does:

1. `--socket` or `REXATTACH_SOCKET`
2. `REX_SERVER`, which Rex sets inside its own terminals, when it names a
   unix socket (`unix:///path` or `/path`)
3. the local server's socket: `~/Library/Application Support/rex/server.sock`
   on macOS, `$XDG_RUNTIME_DIR/rex/server.sock` on Linux

Only a server on the same machine can be reached, through its socket. To
reach a server on another machine, run `rexattach` there, for example over
`ssh -t`.

## How it works

Everything goes over the server's unix socket.

| | |
|---|---|
| control | WebSocket `/api/control`, subprotocol `rex.control.v1`, JSON requests and events. Documented: `rex api list`, `rex api describe METHOD`. |
| output | `data.connect` returns a ticket. Open WebSocket `/api/data` with subprotocol `rex.data.terminal.v1` and send `0x01` followed by the 16 ticket bytes. The server answers with a WELCOME (`0x81`…), then one `GHOSTSNP` libghostty snapshot, then the program's raw VT output, which is written straight to stdout. |
| input | the terminal's `write` method, which takes raw bytes, escape sequences included |
| size | `session.own_block` (`take`), then the terminal's `resize` on every `SIGWINCH` |
| repaint | on each snapshot, the terminal's `format` in `vt` with every `extra_*`, drawn after a full reset. Output that arrives while it runs is dropped, because the repaint already includes it |

**The data-stream handshake isn't documented.** It was worked out from
`rex` 0.1.0-snapshot.2671 (API revision 24); everything else is documented API.
If a Rex update breaks attaching, look at `src/data.rs` first.

## Development

```sh
cargo test                                   # unit, protocol, CLI and pty tests
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

The integration tests run against a fake Rex server on a temporary socket
(`tests/support`), so they never touch a real one. `tests/attach.rs` runs the
real binary in a pseudo-terminal and types at it.

Releases are automatic. Every push to `master` is tested on macOS and Linux, and
[go-semantic-release](https://github.com/go-semantic-release/semantic-release)
reads the [Conventional Commits](https://www.conventionalcommits.org/) since
the last tag: `fix:` makes a patch release, `feat:` a minor one, and nothing
else releases. For each release, the binaries for all four targets are built
with fat LTO and attached to it.

## License

MIT

# rexa

Attach an ordinary terminal, such as Ghostty, Terminal.app, iTerm2 or kitty,
to a block in a [Rex](https://www.superlogical.com/) session. It works like
`tmux attach` does for tmux.

Rex.app is the usual way to see Rex sessions, but it doesn't run everywhere,
for example on older macOS. `rexa` needs only the Rex server and draws
the session in whatever terminal you already use.

> An unofficial client, not affiliated with Superlogical. It speaks the Rex
> server's API, and part of that API isn't documented (see
> [How it works](#how-it-works)). A Rex update can break it.

```sh
rexa                  # the default session's focused pane
rexa 2                # pane 2 of the default session
rexa work             # a session by label, ID, or the end of its ID
rexa work 3           # pane 3 of it (a label or block ID works too)
rexa --help           # also lists the sessions and panes there are
```

Keys work as in tmux, after the prefix **Ctrl-b**:

| Keys | |
|---|---|
| **Ctrl-b d** | detach |
| **Ctrl-b ?** | help: these keys, and which window and pane you're in |
| **Ctrl-b o** | next pane |
| **Ctrl-b** arrow | the pane in that direction |
| **Ctrl-b n** / **p** | next / previous window |
| **Ctrl-b 1** … **9**, **0** | window 1 to 9 (numbered as `rex window ls` does), or 10 |
| **Ctrl-b Ctrl-b** | type Ctrl-b into the pane |

| Option | |
|---|---|
| `-p`, `--prefix ^A` | another prefix key (any `^X`) instead of Ctrl-b |
| `--no-resize` | attach without taking ownership of the block, so its size stays as another client set it |
| `-S`, `--server SERVER` | another machine's server: a saved host's name or `ssh://[user@]host[:port]`, or a unix socket. Also `REXA_SERVER` |

`rexa` shows one pane at a time, full screen: the session's focused
block. Moving between panes and windows changes the session's focus, the way
tmux's keys do, and when another client (Rex on your phone, or `rex focus`)
moves the focus, `rexa` follows it.

While a pane is shown, `rexa` owns its block, so the remote terminal
takes your window's size and follows it when you resize. When you move on or
detach, ownership goes back to the previous owner. If the program in the pane
exits, `rexa` moves to the pane the session focuses next, and exits when
the session has none left.

## Install

Download the archive for your platform from
[Releases](https://github.com/Clete2/rexattach/releases) and put `rexa`
on your `PATH`:

| Platform | Archive |
|---|---|
| macOS, Apple silicon | `rexa-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `rexa-x86_64-apple-darwin.tar.gz` |
| Linux x86_64 (static) | `rexa-x86_64-unknown-linux-musl.tar.gz` |
| Linux arm64 (static) | `rexa-aarch64-unknown-linux-musl.tar.gz` |

Each archive has a `.sha256` file next to it. The macOS binaries aren't
notarized. If Gatekeeper blocks a download, clear the quarantine flag:
`xattr -d com.apple.quarantine rexa`.

Or build from source with Rust 1.100 or newer:

```sh
cargo install --git https://github.com/Clete2/rexattach
```

## Tab completion

Completion covers the options and also **session and pane names**, which
come from the running server as you type. It works in zsh, bash and fish:

```sh
# zsh: ~/.zshrc, after compinit (oh-my-zsh and most setups run it for you)
source <(COMPLETE=zsh rexa)

# bash: ~/.bashrc (eval rather than source <(...), which bash 3.2,
# the macOS default, silently ignores)
eval "$(COMPLETE=bash rexa)"

# fish: ~/.config/fish/config.fish, or on its own line in
# ~/.config/fish/completions/rexa.fish to load it only when needed
COMPLETE=fish rexa | source
```

zsh and fish show what each pane is running next to its number; bash
can only show the numbers.

Panes are numbered 1, 2, 3 … through the session, window by window. Tab
shows each pane's number with what it's running:

```
$ rexa <Tab>
work
1  claude: Fixing the flaky login test
2  fish: ~/src/api, focused
```

`rexa work <Tab>` lists the panes of `work`. When a session has more
than one window, each pane also says which window it's in. A window
without a name of its own is named after the program in its focused pane,
as tmux's automatic-rename does; rexa only shows that name and
doesn't rename the window in Rex. When the server can't be reached, names
complete to nothing after a moment instead of hanging.

## Other machines

`rexa` reaches a Rex server on another machine over ssh, the way
`rex -S ssh://...` does. It runs your own `ssh`, so `~/.ssh/config`, keys
and agents work as usual. The other machine needs Rex installed and its
server running.

```sh
rexa -S ssh://me@devbox                # ad hoc
rexa hosts add devbox ssh://me@devbox  # or save it once...
rexa -S devbox work 2                  # ...and use its name
rexa hosts                             # list saved hosts
rexa hosts rm devbox
```

Saved hosts are Rex's own: this machine's Rex server keeps them, so they
are the same list `rex hosts` shows and the Rex app uses, and a host saved
in one shows up in the others. rexa keeps no files of its own. A host
can have several endpoints, tried in order; rexa uses the `ssh://`
ones.

`-S <Tab>` completes saved hosts, and session and pane names complete from
the remote server too. Completion never prompts: it gives up if ssh would
need a password, and shares one ssh connection for a minute, so the next
Tab is quick.

How it connects: an ssh master connection (where ssh asks for a password
or passphrase, if it needs one), then `rex server status --json` over it to
find the remote server's socket, then `ssh -O forward` to forward that
socket to one in a private directory, `/tmp/rexa-<uid>`. All of it
ends when you detach.

## Finding the server

Without `-S`, `rexa` chooses a server the way `rex` does:

1. `REXA_SERVER`
2. `REX_SERVER`, which Rex sets inside its own terminals
3. this machine's server: `~/Library/Application Support/rex/server.sock`
   on macOS, `$XDG_RUNTIME_DIR/rex/server.sock` on Linux

## How it works

Everything goes over the server's unix socket, forwarded over ssh for
another machine.

| | |
|---|---|
| control | WebSocket `/api/control`, subprotocol `rex.control.v1`, JSON requests and events. Documented: `rex api list`, `rex api describe METHOD`. |
| output | `data.connect` returns a ticket. Open WebSocket `/api/data` with subprotocol `rex.data.terminal.v1` and send `0x01` followed by the 16 ticket bytes. The server answers with a WELCOME (`0x81`…), then one `GHOSTSNP` libghostty snapshot, then the program's raw VT output, which is written straight to stdout. |
| input | the terminal's `write` method, which takes raw bytes, escape sequences included. The local terminal's replies to the program's queries (colors, cursor position, device attributes) are dropped, since the server's terminal has already answered them |
| size | `session.own_block` (`take`), then the terminal's `resize` on every `SIGWINCH`. `session.disown_block` gives it back on moving to another pane |
| panes | the keys call `session.focus_next_pane`, `focus_direction`, `focus_next_window`, `focus_previous_window` or `focus_window`. On every `session_view_changed`, `session.view` says which block is focused; when that changes, the client opens that block's stream instead |
| hosts | `hosts.list`, `hosts.put` and `hosts.remove` on this machine's server |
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

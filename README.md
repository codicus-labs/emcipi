# emcipi

A lean MCP gateway in Rust for Linux, macOS and Windows. It puts any number of MCP servers (stdio or Streamable HTTP) behind a single endpoint and is configured with a TOML file. Uses about 8 MB of RAM, not counting the servers it runs.

## Installation

With [mise](https://mise.jdx.dev):

```sh
mise use -g github:codicus-labs/emcipi                     # release binary, checksum and provenance verified
mise use -g 'cargo:codicus-labs/emcipi@branch:main'        # build the latest main (needs Rust)
```

Binaries for Linux, macOS and Windows are also on the [releases](../../releases) page. To build from source: `cargo build --release`.

> **macOS:** The binaries are not signed. After a browser download, run `xattr -d com.apple.quarantine emcipi`.

## Usage

```sh
emcipi http                    # Streamable HTTP on 127.0.0.1:8808/mcp, one process for all clients
emcipi stdio                   # one gateway per client
emcipi list                    # servers with mode, cached tool count and status; starts nothing
emcipi list --refresh          # test the config: connect all servers, refresh their tool lists
emcipi list github             # tool names of one server
emcipi search "create issue"   # test the tool search
emcipi login sentry            # sign in to an OAuth-protected server
```

Add and remove servers without editing the file by hand. Comments in the config are kept, and a running gateway picks up the change:

```sh
emcipi add fetch -- uvx mcp-server-fetch
emcipi add github --dynamic -e 'GITHUB_PERSONAL_ACCESS_TOKEN=${cmd:gh auth token}' -- npx -y @modelcontextprotocol/server-github
emcipi add docs --url https://example.com/mcp -H 'Authorization: Bearer ${file:~/.secrets/docs}'
emcipi remove docs             # also deletes its cached tools and stored login
```

Use single quotes so the shell leaves the [placeholders](#secrets) alone.

| Flag | Env | |
|---|---|---|
| `-c, --config` | `EMCIPI_CONFIG` | default `~/.config/emcipi/config.toml`, Windows `%APPDATA%\emcipi\config.toml` |
| `-m, --mode static\|dynamic` | `EMCIPI_MODE` | default mode (default `static`) |
| `--idle-timeout SECS` | `EMCIPI_IDLE_TIMEOUT` | stop unused stdio servers, 0 = never |
| `http --listen ADDR` | `EMCIPI_LISTEN` | |
| — | `EMCIPI_AUTH_TOKEN` | bearer token required for inbound HTTP requests |

Logs go to stderr; set the level with `RUST_LOG`.

### Connecting clients

With `emcipi http`, all clients share the same server processes. `/mcp/static` and `/mcp/dynamic` force the respective mode.

```sh
claude mcp add -s user --transport http emcipi http://127.0.0.1:8808/mcp/static
pi mcp add emcipi --url http://127.0.0.1:8808/mcp/static
```

Clients with their own tool search (Claude Code, Pi) use `static`, others `dynamic`.

emcipi implements `server/discover`, stateless Streamable HTTP, and catalog change notifications via `subscriptions/listen` from [MCP 2026-07-28](https://modelcontextprotocol.io/specification/2026-07-28). Upstream connections prefer discovery and fall back to `initialize` for older servers. Clients using the older handshake can still connect.

## Configuration

A complete, commented example: [`config.example.toml`](config.example.toml).

Changes to the file are applied while running (also on `SIGHUP`): unchanged servers keep running, `[http]` settings need a restart.

```toml
mode = "static"
idle_timeout_secs = 600

[servers.github]
command = "npx"
args = ["-y", "@modelcontextprotocol/server-github"]
env = { GITHUB_PERSONAL_ACCESS_TOKEN = "${cmd:gh auth token}" }
mode = "dynamic"
exclude_tools = ["delete_*"]

[servers.docs]
url = "https://example.com/mcp"
headers = { Authorization = "Bearer ${file:~/.secrets/docs}" }
```

### Secrets

Secrets stay out of the config. Placeholders fetch them, freshly on every connect:

| Placeholder | Source |
|---|---|
| `${VAR}`, `${VAR:-default}` | environment variable |
| `${file:path}` | file contents (`~/` and relative to the config) |
| `${cmd:program args}` | output of a program, e.g. `op read …`, `gh auth token` |

`${cmd:…}` runs the program directly, without a shell, so it behaves the same on every OS. For pipes, call the shell yourself: `${cmd:sh -c '…'}`.

stdio servers only see a base environment (`PATH`, `HOME`, locale, proxy, …) plus their own `env`. `inherit_env = true` gives them the full environment.

> **macOS:** When an app or launchd starts emcipi, `/opt/homebrew/bin` is usually missing from `PATH`. Use absolute paths or set `PATH`.

### OAuth

HTTP servers without an `Authorization` header can use OAuth. Sign in once with `emcipi login <server>` (opens the browser) and emcipi stores and refreshes the tokens; `emcipi logout <server>` removes them. On SSH or headless machines use `emcipi login <server> --no-browser`: open the printed URL in any browser and paste the URL it gets redirected to back into the terminal. A running gateway picks up a new login without a restart. Servers without dynamic client registration need `oauth = { client_id = "…", client_secret = "…" }`.

## Modes

- **`static`:** every tool is listed directly as `<server>__<tool>`.
- **`dynamic`:** the client only sees `search_tools`, `describe_tools` and `call_tool` and finds tools itself, which saves context with many servers. The search uses BM25 like Pi; see [`docs/research/tool-search.md`](docs/research/tool-search.md).

The mode can be set globally, per CLI flag, per endpoint or per server (`mode = …`). The server setting wins.

## Resources

In both modes, enabled upstreams can expose resources through `resources/list`, `resources/templates/list`, and `resources/read`. emcipi namespaces resource URIs by upstream, including links in tool results. For example, `file:///docs/readme.md` on `docs` is exposed as `mcp-resource://emcipi/docs/file:///docs/readme.md`. Listings follow upstream pagination and may start stopped servers.

Clients can listen for catalog changes and updates to individual resource URIs via `subscriptions/listen` (MCP 2026-07-28). Older clients receive catalog changes on their session and can use `resources/subscribe` and `resources/unsubscribe` for individual URIs. Updates depend on upstream subscription support. emcipi retries interrupted upstream subscriptions with backoff while the downstream subscription is active. When a watch is restored, emcipi sends a change notification so clients can re-read the resource or catalog. Individual notifications missed during the interruption are not replayed. Legacy HTTP notification streams are resumed by the transport when possible; emcipi cannot detect every permanent stream failure if the legacy session still answers requests. In-flight tool calls are not retried.

## Prompts

Both modes expose upstream prompts through `prompts/list` and `prompts/get`. Prompt names use the same upstream prefix and configured separator as tools (for example, `docs__compose`). emcipi forwards prompt arguments, rewrites resource links in prompt messages, and relays prompt-list change notifications for modern and legacy clients.

## Skills over MCP

Clients that support [the MCP Skills extension (SEP-2640)](https://skills.extensions.modelcontextprotocol.io/) can discover skills from enabled upstream servers using `skills/list` and `skills/get`, and read their files using `resources/read`. This works in both gateway modes and over both transports, with no extra configuration. Listing skills may connect to upstreams even when their tools are cached.

emcipi gives each upstream its own URI namespace. For example, `skill://workflow/SKILL.md` on the `docs` server becomes `skill://emcipi/docs/skill://workflow/SKILL.md`. File content and manifest digests are forwarded unchanged. emcipi does not publish local skill directories or implement the optional `resources/directory/read` method.

## Idle stop and tool cache

With `idle_timeout_secs`, unused stdio servers are stopped together with their child processes, so the `node` behind `npx` goes too. Tool lists are cached on disk, so listing cached tools or restarting emcipi with a warm cache does not start a server. A tool call or skills request can start it again. Active catalog listeners, including legacy sessions, keep connected upstreams running. A subscription to an individual resource keeps its upstream running.

Don't use it for servers that keep session state, such as browser automation or in-memory stores. Set `idle_timeout_secs = 0` for those.

## Commit messages

Use [Conventional Commits](https://www.conventionalcommits.org/en/v1.0.0/): `type(scope): description`, with an optional scope. Use `feat` for features and `fix` for bug fixes, for example `fix(cli): reject invalid config`. Mark breaking changes with `!` before the colon or a `BREAKING CHANGE:` footer. When squash-merging, use the same format for the squash commit message.

## Releasing

Release-plz prepares a release PR when at least one unreleased commit on `main` is a `feat`, `fix`, `perf`, or breaking change. Use `fix(deps)` for a dependency update that needs a release, such as a security fix. Other changes ship with the next release without triggering one on their own. Merge that PR to create the `vX.Y.Z` tag. The tag triggers CI to build binaries and publish the GitHub release; nothing is published to crates.io.

The workflow uses the `RELEASE_PLZ_TOKEN` Actions secret to open release PRs and push tags that trigger CI. Rotate the token before it expires.

# Security

## What Dibber's agents can do on your machine

Dibber runs LLM agents that act on your computer. Know what they can do before
you add a project.

- **Run shell commands.** The `run_command` tool runs any command line the
  model writes, in the ticket's git worktree (Git Bash on Windows when
  installed). Commands can use the network and anything your user account can
  reach. Only the working directory is the worktree; the command itself is not
  confined to it. Commands start with API keys and tokens (names like
  `*_API_KEY`, `*_TOKEN`, `*_SECRET`, `*_PASSWORD`, and your providers' key
  variables) removed from the environment; a project can let one through with
  `[env] pass = ["NAME"]` in `.dibber/project.toml`.
- **Read and edit files.** The file tools (read, write, edit, list, grep) are
  confined to the worktree. Shell commands are not.
- **Use the web.** Agents can search the web and fetch pages with no API key.
- **Run your checks and services.** Agents run the commands in your project's
  `checks`. If you configure backing services, Dibber starts them in Docker.
- **Drive a browser.** Agents can open your app in headless Chrome or Edge,
  click through it and read console errors.
- **Use git and GitHub.** Agents commit on ticket branches. With a GitHub
  remote and a logged-in `gh`, Dibber pushes branches and opens pull requests.

**Without a dev container there is no sandbox.** A model that is confused, or
a project file that tricks it (prompt injection from a web page, a dependency
or a README), can run commands as you.

**With a dev container** (the repo has `.devcontainer/devcontainer.json` and
Docker is running), each ticket's commands, checks and app server run in a
container of their own. Only that ticket's worktree is mounted, never your home
folder or credential files, and the container gets only its own environment
plus what the project's services expose. This limits what a command can read,
but it is not a hard boundary:
- a container can still reach the network;
- it can still change the files of the worktree it works on;
- it is only as isolated as your Docker setup.
By default a container can reach the network. To limit that, set
`[egress] enabled = true` in `.dibber/project.toml`:

```toml
[egress]
enabled = true
allow = ["example.com", "*.example.org"]
```

The ticket's Docker network is then created `--internal` (no route out), and
a small proxy container (built locally from `crates/dibber-egress`, nothing
is downloaded but the pinned official base images) is the only way out. The
container's tools use it through `HTTP_PROXY`/`HTTPS_PROXY`. It allows the
package registries for the manifests it finds (npm, PyPI, crates.io, Go,
RubyGems, Maven) plus `allow`, and refuses everything else; refused hosts are
shown in the command's output. Limits: it is a name allowlist, so an allowed
host can still receive data; a program that ignores the proxy variables gets
no network at all; and the proxy container also publishes the ticket's app
server ports on `127.0.0.1` and forwards them to the container. The agents' web tools run in Dibber, outside
the container, and aren't covered.

If Docker isn't available or the container can't
start, commands run on your machine, and the run log says so.

Advice:

- Only point Dibber at repos and dependencies you trust.
- Do not run Dibber as an administrator or with credentials you can't lose.
  A VM, container or separate user account is safer.
- Keep sensitive files and tokens out of the project folder and your shell
  environment where you can.
- Use the autonomy settings so risky changes wait for your approval.
- Read what the agents propose before you approve a merge.

## API keys

Dibber reads API keys only from environment variables. The config file stores
the name of the variable (for example `api_key_env = "OPENAI_API_KEY"`), never
the key. Dibber does not write keys to disk. On Windows, if the variable is not
in the app's environment, Dibber also looks in your saved user environment.

Commands the agents run (including your checks and the app) get a copy of the
environment without those keys, so a prompt injection can't read them with
`echo $OPENAI_API_KEY`. This is not a sandbox: a command can still read
anything your account can, including keys saved in your user environment on
Windows (the registry), shell profiles such as `~/.bashrc`, and credential
files such as the GitHub CLI's login. Keep keys you can't lose off the machine
that runs agents, and the advice above still applies.

Local model servers need no key.

## Verifying a download

Every release has a `SHA256SUMS.txt` signed with this minisign key. The in-app
updater checks the signature itself and installs nothing that fails it.

```
RWQEedNwRVhWtEs4sLyHyKF7aNVteJPpM5vYErtJvmy0XWxCFM2CS0t3
```

To check a download by hand, put it next to `SHA256SUMS.txt` and
`SHA256SUMS.txt.minisig` from the same release, then run:

```sh
minisign -Vm SHA256SUMS.txt -P RWQEedNwRVhWtEs4sLyHyKF7aNVteJPpM5vYErtJvmy0XWxCFM2CS0t3
sha256sum --check --ignore-missing SHA256SUMS.txt
```

Releases built after this section was added also carry a GitHub build
provenance attestation, which shows the file was built by this repository's
release workflow:

```sh
gh attestation verify <file> -R loam-labs/dibber
```

## Reporting a vulnerability

Please do not open a public issue for a security problem.

Use GitHub private vulnerability reporting. Open the repository's **Security**
tab and click **Report a vulnerability**. Include what you found, the steps to
reproduce it and the version you tested.

We will reply as soon as we can, work on a fix with you, and credit you in the
release notes if you want.

## Supported versions

Dibber is pre-1.0. Only the latest release and the `main` branch get fixes.

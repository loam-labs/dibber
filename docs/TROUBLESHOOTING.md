# Troubleshooting

Find the message you see, then follow the steps. If none fits, open an issue
and say which version you run and what the ticket's run log shows.

## "Needs a model" or the Choose a model card stays

No model is set up yet. Agents can't start without one.

1. Start a model server: Ollama, LM Studio or llama.cpp. Dibber looks on
   `localhost:11434`, `localhost:1234` and `localhost:8080`.
2. Make sure it has a model that can call tools. Models marked `no tools`
   can't be picked. `tools unknown` means the server didn't say, so try it.
3. Click the model on the card. Or open **Settings**, add your server under
   **Providers** and pick a model for each role. Click **Save**.

If your server is on another port or machine, add it in Settings. Any
OpenAI-compatible URL works.

## "Model server down" or "Waiting on the model server"

The server stopped answering, or the model is gone. Work waits and nothing is
lost.

- Start the server again, or load the model.
- Check the URL under **Providers** in Settings.
- For a hosted provider, check that the environment variable holding the key
  is set in the shell that started Dibber. Dibber stores the variable's name,
  not the key. Restart Dibber after you set it.

Agents carry on once the server answers again.

## "The images couldn't be made"

The card says why. Finished images are kept, so **Try again** only makes the
missing ones.

- The image server doesn't answer: start it, then use **Test** under **Models**
  in Settings.
- Too little memory is free: close other programs that use the graphics card or
  a lot of memory. Dibber unloads its own chat model first on Basalt, Unsloth
  Studio, Ollama, LM Studio, llama-swap and llama.cpp's router. With another
  chat server you free the memory yourself.
- The chat model was loaded again by another program: Dibber stops and tries
  again after two minutes.
- None of the looks could be drawn: **Try again** draws the same looks anew.
- **Keep the placeholders** carries on without the images.

## Docker is missing, or the project says "not isolated"

Your repo has a `.devcontainer/devcontainer.json`, but agents' commands are
running on your machine. The banner gives the reason. Common ones:

- **Docker isn't installed.** Install it from docker.com. On Windows, run
  `winget install Docker.DockerDesktop`, then sign out and back in.
- **Docker isn't running.** Start Docker Desktop or the Docker service.
- **Dibber can't run the definition.** `features` and Docker Compose are not
  supported yet. Use `image` or `build` in `devcontainer.json`.

Fix it and the next run uses the container again. Docker is optional. Without
it, everything still works, but checks run with whatever is installed on your
machine. If you don't want containers, remove the `devcontainer.json`.

Projects with `[services]`, such as a database, also need Docker for those.

## The system warns about an unsigned app

Builds are not code-signed, so macOS and Windows warn you the first time. The
downloads come from the project's GitHub Releases page. Compare your file to
`SHA256SUMS.txt` there if you want to be sure.

**macOS** says Dibber "can't be opened" or is from an unidentified developer:

1. Control-click Dibber in Applications and choose **Open**, then **Open**
   again.
2. Or try to open it once, then go to **System Settings > Privacy & Security**
   and click **Open Anyway**.
3. Or run `xattr -dr com.apple.quarantine /Applications/Dibber.app` in a
   terminal.

**Windows** says "Windows protected your PC": click **More info**, then
**Run anyway**. If the zip is blocked, right-click it, choose **Properties**,
tick **Unblock**, and unzip again.

**Linux** has no warning. If the AppImage won't start, run
`chmod +x <file>.AppImage` first.

Prefer not to skip a warning? Build from source with `cargo run --release -p
dibber-app`.

## "... is merged, but its worktree couldn't be removed"

The change is merged and safe. Only the ticket's working folder under
`~/.dibber/worktrees/` was left behind, usually because a program still has a
file in it open. That might be an editor, a terminal, a dev server, or
antivirus on Windows.

1. Close whatever is using that folder.
2. Restart Dibber. It tries again on start and removes leftover folders of
   finished tickets.

If it keeps failing, close everything that uses the folder and run
`git worktree remove --force <path>` in your repo, then
`git worktree prune`.

## The Run button is greyed out

**▶ Run app** works only when `[preview]` in `.dibber/project.toml` has a
`start` command. Approve the setup card, or add it yourself:

```toml
[preview]
setup = "npm ci"
start = "npm run dev -- --port {port}"
```

If you use Docker, the app must listen on `$HOST`, which is `0.0.0.0`, as
well as `$PORT`, or your browser can't reach it. Only one app runs at a time,
so stop the other one first.

## No setup card appeared

The setup run waits until it has a model and the base branch has code. An
empty repo has nothing to set up yet. It runs again by itself when the
project's setup files change. You can also write `checks`, `[preview]` and
`AGENTS.md` by hand. See [Getting started](GETTING_STARTED.md#6-tell-dibber-about-the-project).

## Merges wait: "Base branch checks fail"

The checks fail on the base branch itself, so merges wait for a fix. Dibber
files a ticket for it at the top of To do. Let the agents fix it, or fix the
failing check yourself.

## Banner about backups or commits

No git, no remote, unpushed changes or `gh` not signed in. The banner lists
the steps and clears by itself within a minute of the fix.

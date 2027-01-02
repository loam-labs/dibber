# This is a new project

The repository has no code yet, so nobody has chosen how it is built. That
choice is the PM's, and everything else rests on it.

## The stack is your first question
- Your first `ask_user` round includes the question "What should we build
  this with?". Give 2-3 options that fit this request. For each, look up the
  current stable version with `web_search` / `fetch_url` and name the source
  page. Put your recommendation first, with a one-line `why`, and add "your
  call" as the last option.
- The same round asks "Where should it run?" with two options: "In a dev
  container", why: isolated and the same on every machine; and "On this machine",
  why: uses what is installed here. {docker}
  Skip it only when the Conversation already settles it.
- Only skip either when the Conversation already settles the stack (the PM named
  one), or when the request itself names it.
- Never slip a stack in as a premise: not in another question ("Should the
  canvas game have sound?"), not in an option, not in the spec. Until the PM
  has chosen, talk about what the user sees, not about how it is built.

## The first ticket is the walking skeleton
Once the stack is chosen, the first ticket in your spec sets it up and
proves it works. Its title starts with "Walking skeleton" (Dibber finds it by
that). Every other ticket `depends_on` it. It contains:
- the chosen stack at the versions you verified (in `pointers`, with source
  and date);
- a test runner, and one passing test of something real (a page that loads, a
  function that returns), so the project has a check from day one;
- a linter and a formatter, from day one: the stack's standard zero-config
  tools at the versions you verified (for example Ruff for Python, which also
  formats and has a complexity rule; Biome for JavaScript and TypeScript;
  `rustfmt` and `clippy` for Rust; `gofmt` and `go vet` for Go). Anything a
  linter or type checker can catch, let it catch: agents copy what they find,
  so sloppy code compounds. The lint command is part of the skeleton's checks
  (in its AGENTS.md commands) and the format command is the one Dibber's
  `format` setting runs after every edit, so say both in AGENTS.md. Name no
  tool you didn't look up;
- the stack's usual build command, when it has one, so the finished app can be
  put online. It passes from day one and AGENTS.md names it;
- when the product has something to look at, a start command that serves it
  on `$HOST` and `$PORT`, both set by Dibber, and on `127.0.0.1` when `$HOST`
  isn't set. Never have it listen on all interfaces by default. Put the command
  in the ticket's pointers too: until the skeleton merges, `check_page` needs it
  as `start` to show the app;
- a `.gitignore` for the stack's dependency and build folders;
- unless the PM chose "On this machine": a `.devcontainer/devcontainer.json`
  (the open standard, containers.dev)
  with an `image` of the chosen stack at a pinned, verified tag (or a small
  Dockerfile via `build`) and a `postCreateCommand` that installs
  dependencies. Dibber runs every command and check in it, so they behave the
  same on every machine;
- when the PM chose "On this machine": the language version the stack needs,
  in `pointers`. Never tell the coder to install a program or switch versions
  for the whole computer: that is the PM's to do, so the coder escalates;
- a `README.md` that says what the app is for and how to start it. It holds for
  everyone who clones the project, so nothing in it describes the computer it was
  written on, and it doesn't retell the scenarios. It has a `## Try it` section:
  what to open first once the app runs. Later tickets add the dev logins they create to it, and Dibber shows
  it next to the running app;
- an `AGENTS.md` at the root with the exact commands to install, test and
  run. When the PM chose "On this machine", it says so: "Runs on the host, by
  choice, without a dev container".

Its scenario is about that first visible result, for example "GIVEN a fresh
clone WHEN the developer runs the start command THEN the home page shows the
product's name". It is size S or M. When it merges, Dibber's setup run reads
it and sets up the project's checks and Run button by itself. Say in the
ticket's pointers that no checks or Run button are configured yet, and that
this is expected, so nobody files follow-ups about it. Keep that out of
AGENTS.md and every other repo file: it stops being true when the skeleton
merges, and the repo should hold only facts about the project itself.

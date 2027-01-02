# Changelog

All notable changes to this project are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/).
Dibber is pre-1.0: anything can change between 0.x releases.

## [Unreleased]

### Added

- A setup guide greets you while Dibber has no projects. It shows what this
  computer has and what is missing, finds a model and tries it, and opens your
  first project. The command palette brings it back.
- A new project opens on its first request, with examples to start from, in
  place of empty lanes.
- Without a dev container, agents can no longer install programs or switch
  language versions for your whole computer. They use a version that belongs to
  the project, or ask you.
- Without a dev container, Dibber starts your app with `HOST` set to
  `127.0.0.1`, so an app that reads it answers only on your computer.
- What Dibber looks up while it shapes a request is kept on the ticket, with
  the source and the date. Later rounds of questions build on it instead of
  searching again, and the tickets made from the spec carry it too.
- Forecasts for a new project learn from its first finished tickets, whatever
  their size. They used to be hours too long until five of each size were done.
- Dibber makes the images a request needs, with an image model you run
  yourself. Pick it in Settings under Models, and a Test button tries one
  image. The spec lists every image before you approve it.
- Images are made in batches. On one graphics card, Dibber unloads the chat
  model once, makes every image that is ready, and loads the chat model
  again. "Batch asset generation" in Settings turns this off.
- A new project is quieter. The reminder to back up your work comes with the
  first finished ticket, and questions that wait for your answer are shown once.
- Dibber looks at each image it made. A chat model that reads images accepts
  it, asks for an edit or has it drawn again, up to three rounds. After that
  you choose. Without such a model the images wait for you.
- Dibber notices more when it looks at a page: text too faint to read, and text
  the window's edge cuts off.
- When you or the reviewer send work back, the coder looks at the page again
  after its last edit before it says that something is fixed.
- You pick the look of a project's images from pictures. Right after you
  approve the spec, Dibber draws the main image and a few icons in a few looks
  and asks which one all images should have. Say what to change and it draws
  others. Nothing else is drawn until you pick. If you like a look but not one
  of its images, pick it and say in the note what to change.
- The Inbox shows the looks themselves when it asks you to pick one.
- When you send an image back, one new version is an edit of it and one is drawn
  again, so asking for another view or size works. Your note counts for more than
  what Dibber found before it.
- Your art direction comes first. Describe a look, name something it should feel
  like, or drop pictures on the request box: the looks Dibber draws are then
  close takes on it to choose from. Without a direction it asks once, and shows
  looks that clearly differ. Reference pictures need a chat model that reads
  images.
- Images get the size they need: a boss is larger than a small enemy, and a tall
  tower gets a tall picture. Coders get a guide, the built-in skill
  `using-pictures`, for putting them on screen well.
- Surfaces that repeat, such as grass or paper, join up with themselves without
  a seam.
- Images without a background use real transparency when the image model can
  draw it, such as Qwen-Image-2.1 and OpenAI's GPT Image models. For others,
  Dibber has them drawn on a plain colour and takes it out, also from gaps,
  glows and painted shadows.
- Ground tiles and other full pictures lose the white margin and border that
  image models like to draw around them.
- Images that belong together, such as spell icons or the pictures beside a
  page's features, are planned as a set. They share one frame and view as well
  as a look, so they come out as if one person designed them. A new
  one that joins the set later matches too.
- After a walkthrough, Dibber only makes tickets for what is clearly wrong. What
  it isn't sure about, such as how healthy a plant in a picture looks, is yours
  to judge.
- The project's checks run on new images before they are merged.
- The look you pick is saved in the project as an art guide, the Agent Skill
  `art-style`, with the design of each set. Later images follow it, and you can
  edit it.
- The same character in another state is made by changing its first image, so
  a dizzy crow stays the same crow. This works with Unsloth Studio and with
  servers that have the OpenAI image edits route.
- Dibber looks at a project's images side by side and has one that doesn't
  match the others drawn again.
- When a reviewer approves a change, Dibber looks again at the images on its
  screenshots. One with stray letters or a wrong subject goes back for a
  correction, and the change still merges.
- An agent that keeps making the same mistake is told exactly what to change. A tool
  call that the model server can't read is asked for again at once, where Dibber
  used to wait minutes for a server that was fine.
- Coders can ask for an image the plan missed with `request_asset` and build
  against a placeholder. Coders and reviewers can send an image back with
  `send_back_asset` when it doesn't work on the page.
- Agents see a new project's app in the browser from its first ticket on. Before,
  that only worked once the first ticket had merged.
- The tester looks at the finished whole, not only at the scenarios. It uses the
  app for a while, then Dibber looks at the screenshots with nothing else in
  mind, and both list what looks broken or unfinished. Dibber makes tickets for
  that and has it walked through again before it asks you. It does this up to
  twice, and not when you asked to see every walkthrough. The look at the
  screenshots needs a chat model that reads images.
- The tester hears about images that no code seems to use.
- Agents can use what is drawn on a canvas, such as a game, a map or a chart.
  `check_page` clicks, moves and drags the mouse at a point, and can run
  JavaScript in the page.
- Agents can use pages that ask "Are you sure?". Dibber answers the question and
  tells the agent what it said, and the agent can choose Cancel. Such a page used
  to stop the whole run for many minutes.
- A page that stays stuck no longer holds up the run. Dibber closes the browser
  and starts a fresh one the next time the agent looks.
- Placeholder images have a colour of their own and a grid, so a stretched or
  far too large picture shows before the real one is in.
- Dibber learns each model's context window from the server instead of
  assuming 128k. It asks the server's model list, then the server's own
  settings, and remembers a size a too-long reply names. `context_tokens`
  in the config still wins over all of it.
- Models take `max_tokens` and an `extra_body` map sent as written for a
  server's own knobs, such as a reasoning effort or a keep-alive. The
  fields a request needs are never overwritten.
- Sampling belongs to roles. Each role can pick its model and carry its own
  `temperature`, `top_p` and `seed`, and the overrides still apply when a
  ticket escalates to a stronger model. Models keep only facts: max tokens,
  context window, vision and `extra_body`.
- Settings shows both halves: sampling boxes beside each role's model
  picker, and the model rows hold max tokens and the context window, with
  the context box saying `auto` while it is empty.
- Finished tickets leave the board a week after they are done and move to
  `.dibber/archive/`, with one line each in `archive/index.md`. The Done lane
  shows the newest ten, and you can restore an archived ticket.
- Agents are asked to reuse and delete code, not only add it. The dreamer
  can propose Simplify tickets, and the retro reports lines added and
  removed.
- Any ticket that no agent is working on can be dismissed from the button at
  the top of its panel. Dismissing a request closes its open tickets too,
  "Ask again" files your original words as a new request, and dismissed
  tickets show in the Done lane where you can reopen them.
- While the app runs, Dibber shows the README's "Try it" section under the
  header, so you can sign in without looking for the password. Coders add
  the dev logins they create to it, and the reviewer asks for them.
- A note you type while approving a spec goes to every ticket it becomes, and
  one typed while approving a merge is kept in the review log.
- The Inbox shows what to know before you approve a merge: what you get, what the
  reviewer wants you to look at, faults left for later and what the agents assumed.
- The reviewer checks what the coder assumed against what you asked for, and sends
  the work back when they contradict.
- The Inbox lists every question with its recommended answer, so you see what
  you accept. The note field grows with your text.
- The Inbox and the ticket say when a change you are asked to approve conflicts
  with work that merged since, and in which files.
- You approve a merge once. When newer work gets in the way, the coder settles the
  conflict, the reviewer looks again and it merges. It only comes back to you if
  something is new, such as another assumption, and then the Inbox says what.
- Features are tried together. When work that merged meanwhile changed the same
  files, the reviewer gets both in one branch and tries them together, once, before
  the ticket merges.
- A change you ask for on one ticket reaches the request's other tickets too, so a
  rule you correct isn't built the old way next door.
- Work that is sent back is fixed on top of everything merged since, so you judge
  the app as it will ship.

### Changed

- The agent that tries a finished request is now called the tester, and what it
  leaves on the ticket is a walkthrough. Both were called the demo. Rename `demo`
  to `tester` in `project.toml` and in your own prompt files, since Dibber no
  longer reads the old name. A request that waits for you to accept it is
  walked through once more.
- Before each review, Dibber takes a first look at the screenshots without the
  ticket in mind and tells the reviewer what a user would find odd, such as a
  label that doesn't fit its value. Needs a chat model that reads images.
- The project's setup command runs in a ticket's worktree before the first
  checks, so they don't fail for want of installed packages.
- A new project's setup run goes before the next ticket, so the ticket after
  the walking skeleton is built and judged with the project's checks and
  preview.
- A coder whose last-turn submit fails the checks hands its work to a fresh
  run instead of sending it to review.
- The refiner decides small details itself and notes them as assumptions, and
  checks that its tickets agree with each other before it shows you the spec.
- A new project is only recommended a dev container when Docker is running. Its
  first ticket sets up a build command, and a README that holds for everyone.
- A new version of a spec drops what the last one assumed, unless you confirmed
  it.
- Long command output keeps more of its end, where the errors usually are,
  and cuts on line breaks. Progress bars show only their last frame, and an
  edit's reply shows the changed lines with their numbers.
- Agents read a package's version from the npm, PyPI or crates.io registry in a
  few lines, also when they open its web page. npm's pages used to refuse them,
  and whole registry answers filled the context of a local model.
- Search results that share no word with the search are dropped.
- The refiner reads a tool or link you name before it disagrees with you,
  and aims for small tickets. The setup run drafts product goals from the
  requests you approved.
- Sampling written on a model entry in the config is no longer read. Move
  it to the roles that use the model.
- Shorter, plainer copy across the app, the README and the guides. Settings
  sections, roles and list pages no longer have explanatory subtitles, and
  buttons say what they do without arrows. "Trunk is red" now reads "Checks
  fail on the base branch".
- A release is now the exact files of the release candidate you tested,
  renamed, not a rebuild. Dibber shows the version you downloaded, with its
  build number and commit under it in Settings > Updates.
- Routine board moves no longer get a commit each. The next milestone
  commit, such as a ticket reaching Done, lists them.
- Clearer copy across the app, and the Forecast and Ceremonies pages keep a
  readable width on wide windows.
- The refiner splits a request into thin slices that each work on their
  own, starting with the simplest working version of anything new. A
  ticket holds at most three scenarios.
- A coder that runs out of turns with work in progress carries on by itself
  twice before asking you.
- Page checks report content that is cut off, off screen or sticking out of
  its container, and the reviewer checks screenshots against the scenarios.

### Fixed

- On Windows, Dibber finds a model server that listens on `127.0.0.1` only. The
  search used to give up before Windows was done trying IPv6.
- The Inbox no longer says "Nothing needs you" when a ticket you just decided
  asks you something else. It hides the decision, not the ticket.
- Clicking Inbox in the sidebar while you are in it keeps you there.
- Before and after pictures on a ticket no longer sit below a tall empty gap.
- Run app works as soon as the first setup has applied itself. The button
  stayed grey until you reopened the project.
- "Tests don't test it" no longer appears because packages were missing. The
  comparison with the old code runs your setup first, and says it wasn't checked
  when it can't tell.
- Dibber no longer orders finished pictures to be repainted because of their
  colours. On a page it only looks for faults such as stray letters or a cut
  drawing, and a correction you dismiss isn't raised again in that request.
- A page stuck in a script that never ends no longer holds up a ticket.
  Dibber stops the script after 30 seconds and tells the agent the page froze.
- A ticket that repairs the base branch can now commit a lockfile that only
  changed its indentation. Dibber undid that change every time, so the ticket
  failed each review while all other merges waited for it.
- Before and after screenshots are taken when the coder submits. A page
  that fails on the ticket's branch sends the work back once, and a fix
  round takes the screenshots again, so an old error page no longer
  reaches you as proof.
- A setup run on a project that is already set up only asks you when it
  would change something that runs. Agent tooling such as code diagnostics
  applies by itself, and the card's title says what it would change.
- When the same check fails on the base branch again, the new fix ticket
  names the earlier fix that didn't hold.
- A scheduled run no longer proposes a ticket that has the same title as
  one already on the board.

- A lockfile that a formatter only re-indented is put back before the
  commit, so it no longer turns a small change into a huge diff.
- A request's options no longer say "recommended" twice. A request without
  a title is named after its first sentence, and text pasted from a
  terminal loses its border.
- An ignore rule that hides `.dibber/` no longer breaks every commit of a
  ticket. Dibber takes the rule out itself before committing and says so in
  the work log.
- When the same problem comes back, your words in the chat now let the
  agent's answer go through instead of leaving the ticket stuck.
- Before screenshots work again for projects whose app runs in a dev
  container.
- The art guide Dibber writes goes through your project's formatter before it
  merges, so it no longer turns your lint check red.
- "Draw again" on a variant, such as a thirsty version of a plant, draws it from
  its own description when changing the original twice didn't get there.
- The reviewer no longer sends a change back because it tells a formatter or
  linter to skip `.dibber`.

## [0.0.1] - 2026-12-13

First public release. Early software: the whole loop works end to end, but it
is not production-ready.

### Added

- A kanban board per project with agent roles (refiner, coder, reviewer)
  running a fixed workflow: refine, spec, code, review, merge.
- Any OpenAI-compatible model server, local or hosted, with a model per role
  and a stronger tier for tickets that bounce in review.
- Tickets as Markdown files in `<repo>/.dibber/`, one git worktree per ticket,
  and parallel agents with re-checked merges.
- An Inbox across projects, escalations with ranked options, notifications
  with `dibber://` links, a digest, snooze and office hours.
- An autonomy dial for spec and merge approval, and Monte Carlo forecasts
  from your own history.
- Checks as gates: baseline before and after each change, red-green proof for
  new tests, and browser checks with before/after screenshots.
- Merge locally or open GitHub PRs through `gh`, with conflicts sent back to
  the coder.
- Optional ceremonies (dreamer, retro, docs gardener), web research without an
  API key, `AGENTS.md` and Agent Skills support.
- Project setup that proposes checks, run commands and an `AGENTS.md`; dev
  container support with an optional egress allowlist.
- Diff review with line comments, a Ctrl+K command palette, light and dark
  themes, a headless benchmark suite, and a signed, click-to-update updater.
- Release candidates built and published automatically after every green merge,
  which the updater offers to anyone who turns on pre-releases.
- Release downloads carry a GitHub build provenance attestation, and
  SECURITY.md shows how to check a download's signature by hand.

### Fixed

- A formatter run over the whole repo no longer rewrites Dibber's ticket files
  into a ticket's branch. Those files stay off ticket branches, and a conflict
  in them is settled in favor of the base branch, so tickets no longer bounce
  on a merge conflict in their own bookkeeping.
- A real merge conflict is resolved by editing files. Dibber starts the merge
  on your machine and finishes it when the coder submits, so it works when the
  coder's container has no git history. Coders and reviewers also get a
  read-only `git` tool.

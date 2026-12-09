# Benchmarks

A fixed suite of requests, run headless, so a prompt, skill or harness change
can be A/B'd before it is kept.

```
dibber --bench smoke                       # models from ~/.dibber/config.toml
dibber --bench bench/smoke.toml --provider scripted   # canned run, no model
dibber --bench smoke --out bench/results --max-minutes 20
dibber --compare bench/results/a.jsonl bench/results/b.jsonl
dibber --bench smoke --edit-mode hashline      # A/B the coder's edit tool
dibber --bench smoke --compaction elide        # A/B how long runs make room
```

`--bench <suite>` takes a path or a bare name (`bench/<name>.toml`). Exit code
is 1 if a case that ran failed.

## Suite format (`bench/*.toml`)

```toml
name = "smoke"
[[case]]
name = "add-function-with-test"
seed = "fixtures/shell-lib"      # folder next to the suite, or a git URL
commit = ""                      # for a URL: the commit to check out
request = "Add an add(a, b) function to lib.sh, with a test."
scenarios = "GIVEN lib.sh WHEN I run add 2 3 THEN it prints 5"
checks = ["sh test.sh"]          # must all exit 0 on the merged base
requires = ["sh"]                # case is skipped if one is not on PATH
max_turns = 60                   # per agent run (optional)
max_minutes = 30                 # wall clock cap (optional)
[case.scripted_files]            # only for --provider scripted
"lib.sh" = "..."
```

### Case kinds

`kind` is `request` (default), `onboard`, `ask` or `refine`. `bench/onboard.toml`
uses `onboard` and `ask` on `fixtures/shell-app`, a shell project with a
`test.sh`:

```toml
[[case]]
name = "onboard-shell-app"
kind = "onboard"
seed = "fixtures/shell-app"
expect_checks_contain = ["test.sh"]  # optional: some proposed check has it
scripted_checks = ["sh test.sh"]     # scripted provider only
scripted_preview = ""                # scripted provider only: a start command

[[case]]
name = "ask-which-tests-exist"
kind = "ask"
seed = "fixtures/shell-app"
request = ""                         # optional: run this request to done first
question = "Which tests exist?"
expect = ["test_shout"]              # every substring, case-insensitive
scripted_answer = "..."              # scripted provider only
scripted_sources = ["test.sh"]
```

- **onboard**: runs the setup pass through the orchestrator. Passes when a
  proposal card appears with at least one check and every proposed check
  verified (Dibber's own run of it on a clean copy). Records checks proposed
  and passed, and whether a preview (run command) was proposed.
- **ask**: sends `Command::Ask`. Passes when an answer arrives that cites at
  least one source and holds every `expect` substring. Records answer length
  and source count; its turns and tokens are added to the totals.

- **refine** (`bench/new-project.toml`): an empty seed (README only) and a
  request; only the refiner's first round runs. Passes when its first
  question is about the stack, offers 2-3 real options plus a "your call"
  style one, and cites a version source (a URL or date in at least one option,
  or in the question's `why`). Plain checks on the structured question, no
  LLM judge. Records turns, tokens, minutes and the option count.

  ```toml
  [[case]]
  name = "stack-question-empty-repo"
  kind = "refine"
  request = "Build me a small browser game where you dodge falling blocks."
  scripted_options = ["...", "...", "Your call"]   # scripted provider only
  ```

Each case gets a throwaway repo; every autonomy gate is `never`, so the run
goes from request to done with no one clicking. Questions from the refiner get
one canned "use your best judgment" answer (up to 3). Checks are data: a shell
command in the project's shell, so nothing is tied to a language.

## Results

One JSONL line and one markdown table per run, in `--out` (default
`bench/results/`, git-ignored). Per case: `pass` (finished and checks green),
`bounces` (sends back to the coder), `turns`, `tokens_in/out/cached`,
`minutes`, `escalations`, and `demo` (request cases with scenarios: the run
continues through acceptance and the demo must pass every scenario; blank
when none ran). Onboard cases add `checks_proposed`, `checks_passed`,
`preview_proposed`; ask cases `answer_len`, `sources`; refine cases `options`.
Every case records `edit_mode` and `edit_errors` (failed `edit_file` calls,
counted from the run transcripts). Bounces, escalations and tokens come from
`.dibber/metrics.jsonl`; turns from the event stream.

`--compare` prints per-metric changes (a to b) for cases in both files, then
totals. Run the same suite on the same model before and after a change; one
run is noisy with real models, so repeat it.

## Edit modes: replace vs hashline (first run)

`smoke` on a local 35B MoE model, one run per mode:

| | replace | hashline |
|---|---|---|
| pass | 3/3 | 3/3 |
| turns | 61 | 60 |
| tokens in | 398k | 367k (-8%) |
| tokens out | 14.1k | 13.0k (-8%) |
| minutes | 4.2 | 3.8 |
| failed edits | 0 | 0 |

Too small to decide on: the fixtures are a few lines long, one run each is
noisy (add-file went the other way), and neither mode missed an edit. The
default stays `replace` until runs on bigger files, more than one language and
a second model family show a clear win.


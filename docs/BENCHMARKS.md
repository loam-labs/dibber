# Benchmarks

A fixed suite of requests, run headless, so a prompt, skill or harness change
can be A/B'd before it is kept.

```
dibber --bench smoke                       # models from ~/.dibber/config.toml
dibber --bench bench/smoke.toml --provider scripted   # canned run, no model
dibber --bench smoke --out bench/results --max-minutes 20
dibber --bench smoke --repeat 3            # each case 3 times, compared by median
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
`minutes`, `escalations`, and `walkthrough` (request cases with scenarios: the
run continues through acceptance and the walkthrough must pass every scenario;
blank when none ran). Onboard cases add `checks_proposed`, `checks_passed`,
`preview_proposed`; ask cases `answer_len`, `sources`; refine cases `options`.
Every case records `edit_mode` and `edit_errors` (failed `edit_file` calls).
From the run transcripts, it also records `peak_prompt_tokens`, the largest
prompt of any one turn, which shows how full the context got, and `top_tool`,
the tool whose output took the most context and its share. `rep` says which
repeat of the case a line is. Bounces, escalations and tokens come from
`.dibber/metrics.jsonl`; turns from the event stream.

The summary ends with the headline numbers: pass rate, tokens per passed run,
minutes per passed run, and the share of input tokens served from the prompt
cache. Cost per passed run charges failed runs to the passes, so a change that
saves tokens by failing more doesn't look like a win. With `--repeat`, a table
of each case's median and range follows.

`--compare` prints per-metric changes (a to b) for cases in both files, then
totals, then the headline numbers. A case run several times counts by its
median, and pass by the share of runs that passed.

## Keeping a change

Change one thing at a time: a prompt, a skill or one harness component. Run
the same suite on the same model before and after, with `--repeat 3` or more,
since one run of a real model is noisy. Keep the change only if the pass rate
is no worse and tokens per passed run drop. The smoke fixtures are a few lines
long, so context numbers barely move there; check context changes on a real
project too.

## Reading a real project

`dibber --report <repo>` prints the retro's numbers for a project, whole,
without running a retro: flow, reviews, escalations, runs and tool errors per
role, input tokens and cache hits, and "Where context went", which has each
role's first-turn prompt, its largest prompt and the tools whose output filled
the context. It ends with what each role's fixed prompt is made of today:
shared rules, role prompt, skill index, project instructions and tool
definitions, all of which go with every turn. Add `--since 2026-12-14` to see
only what happened from that date on, which is how you check a change against
real work, or `--since-last-retro` for what happened since the last retro.

Use it to pick what to change, then the bench to check that the change helped.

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
noisy (add-file went the other way). The failed-edit counts are not reliable:
until the bench read transcripts the way they are written, it counted none. The
default stays `replace` until runs on bigger files, more than one language and
a second model family show a clear win.


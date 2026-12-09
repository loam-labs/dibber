---
name: writing-tests
description: "Before writing or judging a test, load this to make it catch real breakage (public interface, literal expectations, mocks only at boundaries)"
metadata:
  dibber-roles: coder reviewer
---
<!-- Condensed from ideas in Matt Pocock's `tdd` skill (github.com/mattpocock/skills, MIT). -->

# Writing tests that catch real breakage

A good test fails when the behaviour the user relies on breaks, and keeps
passing when you refactor the internals.

## Steps
1. Pick the scenario's entry point: the function, command, endpoint or page the
   user or calling code actually uses. Test through that.
2. Write the GIVEN as real setup, the WHEN as one call or action, the THEN as
   an assertion on what comes out or what the user sees.
3. Write the expected value as a literal or a known-good example, worked out by
   hand from the scenario.
4. Run it and watch it fail for the reason the scenario names, then make it pass.
5. One behaviour per test, named after the scenario.

## Shapes to recognise
- **Coupled to internals:** asserts which private helper was called, in what
  order, or checks internal state. It breaks on refactors and stays green on
  real bugs. Assert on the result instead.
- **Tautological:** the expected value is computed with the same logic as the
  code (`expect(total(items)).toBe(items.reduce(...))`). It can't fail. Use a
  literal: `expect(total([2, 3])).toBe(5)`.
- **Horizontal:** all tests first, all code after. Go one scenario at a time so
  each test shapes the next bit of code.
- **Padding:** tests for getters, framework behaviour or trivial wiring. Spend
  the effort on the scenario's logic and edge cases (empty, first time, error).

## Mocks and fakes
- Fake only what crosses the system boundary: network calls, external APIs,
  time, randomness, and sometimes the database or file system.
- Use the real thing for the project's own modules.
- When code is hard to test, pass the boundary in (a clock, a client, a path)
  instead of reaching for a mock library.
- Prefer a temp directory or in-memory database over mocking file or SQL calls
  when that is cheap.

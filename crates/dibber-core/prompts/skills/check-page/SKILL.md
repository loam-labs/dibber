---
name: check-page
description: "Check anything a user sees (pages, forms, layouts) in a real browser with check_page"
metadata:
  dibber-roles: coder reviewer
---
# Checking UI work with `check_page`

`check_page` opens the real app in a headless browser and reports what is on
screen: status, title, console errors, failed requests, the controls you can
click, visible text, and layout problems: what doesn't fit, what the window's edge
cuts off, and text too faint to read. One call beats guessing from code.

## How
1. Open the page the scenario is about: `{"target": "/settings"}`. The app's
   dev server starts on first use; later calls reuse it and keep state
   (logins, form input).
2. Do the scenario's steps in the same call (`click`, `type`, `wait_for`...),
   then read the report: does the user see what the scenario promises?
3. Treat these as bugs: console errors, failed requests, missing text, a
   control you expected but isn't listed, a broken layout in a screenshot.
4. Narrow screens: if the ticket mentions phones or narrow screens, check
   again with `"viewport": "mobile"` and fix any "horizontal overflow".
5. Something that grows, such as a list, is right only when it is full too: add
   one more item than fits, one of them with a long name, and look at the
   default size and on `mobile`.
6. A canvas (a game, a map, a chart, a drawing tool) has no elements to find.
   Take a screenshot, read the position off it, and `click`, `hover` or `drag`
   at `x` and `y`. The screenshot has the size of the screen, so its pixels are
   the ones to use. Play it for real: do what the scenario does, wait, and look
   again. To reach a late state, such as the last level, a `js` step can set it.
7. Omit `target` to look at the current page again (e.g. after async work,
   with a `wait_ms` or `wait_for` step); giving `target` reloads it.
8. Name a `screenshot` only when you want to see the picture; text is
   usually enough and cheaper. On a canvas only the picture shows anything.

## For the coder's submit
For visible changes, list `screenshots` in `submit_for_review`: the 1-3 pages
(and steps, if needed) that show the change best. Dibber captures them before
and after your change for the reviewer and the product manager.

## For the reviewer
Don't re-check what the before/after screenshots already show. Use one or two
targeted calls for a scenario nothing else covers, then decide.

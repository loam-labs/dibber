---
name: merge-conflicts
description: "Resolve the conflict markers Dibber left when the ticket came back with a merge conflict"
metadata:
  dibber-roles: coder
---
# Resolving a merge conflict

The ticket came back because your branch no longer merges cleanly into the
base branch: another ticket changed the same lines after you started. Dibber
has already started the merge in your worktree. The Review log names the base
branch and the conflicting files, and each of them now holds conflict markers.

Don't run git to merge, add or commit: your shell may have no git history, and
Dibber finishes the merge itself when you submit. You only edit files.

1. Open each conflicted file. Every `<<<<<<<` / `=======` / `>>>>>>>` block has
   your side first and the base branch's side second.
2. Resolve each block by keeping **both** intents: the other ticket's change is
   already shipped and reviewed, so don't drop it; fit your change around it.
   Delete the marker lines.
3. Re-read the code around each resolution: renamed functions, moved code and
   changed signatures from the other side often need your code adjusted too.
   The `git` tool (`diff`, `log`, `show`) shows what the base branch changed.
4. Search for leftover markers (`grep` for `<<<<<<<`). Dibber refuses a submit
   while any remain.
5. Run the project's checks and your scenario tests again, then submit.
   In `responses`, say which files conflicted and how you resolved them.

Files under `.dibber/` are Dibber's own bookkeeping, not yours; leave them alone.

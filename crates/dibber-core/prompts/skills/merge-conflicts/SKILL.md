---
name: merge-conflicts
description: "Bring your branch up to date when the ticket came back with a merge conflict"
metadata:
  dibber-roles: coder
---
# Resolving a merge conflict

The ticket came back because your branch no longer merges cleanly into the
base branch: another ticket changed the same lines after you started. The
Review log names the base branch and the conflicting files.

1. `git merge <base>` in your worktree (merge, don't rebase: Dibber pushes
   with --force-with-lease, and a merge keeps the review history readable).
2. `git diff --name-only --diff-filter=U` lists the conflicted files. Open each
   and resolve every `<<<<<<<` / `=======` / `>>>>>>>` block by keeping **both**
   intents: the other ticket's change is already shipped and reviewed, so
   don't drop it; fit your change around it.
3. Re-read the code around each resolution: renamed functions, moved code and
   changed signatures from the other side often need your code adjusted too.
4. `git add` the resolved files and `git commit --no-edit` to finish the merge.
   Check `git status` says nothing is unmerged and no conflict markers remain
   (`git grep -n "^<<<<<<<"`).
5. Run the project's checks and your scenario tests again, then submit.
   In `responses`, say which files conflicted and how you resolved them.

Dibber refuses a submit while a merge or rebase is still in progress.

Files under `.dibber/` are Dibber's own bookkeeping, not yours. If one of them
is in conflict, keep the base branch's copy (`git checkout <base> -- .dibber`)
and don't edit them by hand.

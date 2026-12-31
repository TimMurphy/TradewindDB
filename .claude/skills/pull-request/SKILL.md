---
name: pull-request
description: Review the current changes, fix every finding, then commit, push and open a pull request.
disable-model-invocation: true
---

# Pull request

Take the current changes from the working tree to an open pull request. Running this command is the user's approval to commit, push and open the pull request, so do not ask again for those. Do the steps in order. If one fails and you cannot fix it, stop and say which steps are done and which are not.

Extra instructions from the user, if any: $ARGUMENTS

## 1. Check the starting point

- Run `git status` and `git fetch`, and look at the full diff, including
  untracked files and any commits that are not on `origin/main`.
- If there is nothing to put in a pull request, say so and stop.
- Run `gh auth status`. If `gh` is missing or logged out, tell the user now, then
  carry on. Steps 2 to 4 may still work.
- If the current branch is `main`, or its pull request is already merged, or no
  branch is checked out (a detached HEAD), create a new branch with a short
  descriptive name. Base it on `origin/main` and bring the uncommitted changes along. Never commit to `main`.
- If `gh` cannot say whether the pull request is merged, check whether the branch's
  commits are on `origin/main`. If that does not settle it, ask the user.
- If the old branch has commits that the new one would leave behind, list them and
  ask whether to bring them along. On `main` or a detached HEAD, those are the
  commits that are not on `origin/main`. On a merged branch, they are only the
  commits after the pull request's `headRefOid`, because a squash or rebase merge
  gives the earlier ones new hashes on `origin/main`.
- If some changes look unrelated to the rest, name them and ask whether to include
  them. Set aside the files the user does not want, so that the review and the checks
  see only what will be pushed:
  1. Run `git reset` to unstage everything. Otherwise the stash fails, or also saves
     other staged files.
  2. Run `git stash push -u -- <files>`, and check with `git status` that only those
     files are gone.
  3. After step 4, or before stopping early, run `git stash pop`. If a merge is
     unfinished, run `git merge --abort` first. If the pop fails, tell the user that
     their changes are still in the stash.
- If the branch is behind `origin/main`, merge `origin/main` into it, because GitHub
  only merges a branch that is up to date. If uncommitted changes get in the way,
  commit them first as step 3 describes, then merge. Step 2 then covers the result.

## 2. Review and fix

- Run the `code-review` skill on everything that will be in the pull request,
  including untracked files. The review reads the diff, which leaves those out, so
  run `git add -N <file>` on each one first.
- Fix every finding. If a finding is wrong, or fixing it needs a decision from the
  user, leave it and give the reason in the final summary.
- Run these checks and fix any failures:
  - `cargo fmt --all`
  - `cargo clippy --locked --all-targets -- -D warnings`
  - `cargo test --locked`
- If the fixes were substantial, review them once more, then run the checks again.

Do not go on while a check is failing.

## 3. Commit

- Stage all staged, unstaged and untracked changes with `git add -A`.
- Check the staged file list. Leave out secrets and untracked build output, and
  mention them in the summary. Do commit changes to `Cargo.lock`, because CI fails
  without them.
- If nothing is staged because the work is already committed, skip the commit and go
  on to step 4.
- Commit with a short message in the imperative that describes the change.
- If Git has no author identity, stop and ask the user to set one.

## 4. Push

- Check every commit in `origin/main..HEAD` for secrets, not only the latest, because
  the whole history is pushed. If there is one, stop and tell the user, even if a
  later commit removed it.
- Run `git push -u origin HEAD`. Never force-push.

## 5. Open the pull request

- If the branch already has an open pull request, update its description if needed
  instead of opening another.
- Otherwise run `gh pr create --base main` with a clear title and a description
  covering what changed, why, and how it was tested.
- Do not merge it.

## 6. Report

Give the user the pull request link, the findings that were fixed, and any that
were not, with the reasons.

## 7. Offer to clean up

Only do this if the pull request was opened or updated successfully.

- Ask the user whether to switch to `main` and delete the current local branch.
  Name the branch in the question, and say that the branch on GitHub and the pull
  request will stay. Wait for the answer.
- If they say no, leave everything as it is.
- If they say yes:
  1. Run `git fetch --prune` and `git status`. The only uncommitted files allowed
     are the ones left out of the commit. If there are others, stop and tell the user.
  2. Check that the branch's latest commit is safe on GitHub:
     - If `origin/<branch>` exists, it must contain every commit on the branch.
     - If it is gone, `gh pr view <number> --json state,headRefOid` must show that
       the pull request is merged and that `headRefOid` is the branch's latest
       commit.

     Otherwise, stop and tell the user.
  3. Note the branch's latest commit hash, then run `git switch main` and
     `git pull --ff-only`. If either fails, stop and tell the user.
  4. Run `git branch -d <branch>`. This works before the pull request is merged,
     because Git compares the branch with `origin/<branch>`. Use `-D` only if
     `origin/<branch>` is gone and the merged check above passed. If `-d`
     refuses for any other reason, stop and tell the user.
  5. Tell the user how to get the branch back: `git switch -c <branch> <hash>`.

Never delete the branch on GitHub.
Each JSON file here is the record of one gated commit, written by `scripts/factory/gate.py`.
It lists the tier, the changed paths, every gate with its status and seconds, and the diff size.
The file is committed together with the change it describes, so the commit holds its own evidence.

## Landing a change

1. `python3 scripts/factory/prereview.py --task N --branch B`. Fix the branch and repeat until it passes.
2. `git merge --squash B` on main.
3. `python3 scripts/factory/gate.py commit --task N -m "..."`.

Step 1 runs the blind review on the branch in a temporary worktree under `~/.cache/idb-prereview/`.
A block costs about 2 minutes and no build. The result is advisory. The full gate in step 3 runs its own review on the exact staged tree.
Exit codes: 0 passed, 1 blocked, 2 could not run (bad branch, merge conflict, a teeth patch that does not apply, reviewer unavailable).
The droid result file is copied to `results/droid/` in your checkout, because it is the cost record.
A change that touches only docs or scripts has no review gate, so step 1 runs no review for it.
Use `--keep` to keep the temporary worktree.

# Nightly job timer (systemd user units, no root)

The units run `scripts/factory/nightly.py` from the main checkout at `/home/h/Projects/interchangedb`
every day at 01:30. Results go to `results/nightly/<date>/` (not committed).

The job never runs in your working checkout. It keeps its own checkout of `main` at
`~/.cache/idb-nightly/checkout` (a detached git worktree, reset and cleaned on every run, so
keep nothing in it) and builds into `~/.cache/idb-nightly/target`. Results go to
`results/nightly/<date>/` in the main repository; `summary.json` records the commit tested.
If the checkout cannot be prepared the job exits 2.

Install:

    mkdir -p ~/.config/systemd/user
    cp scripts/factory/nightly/idb-nightly.service scripts/factory/nightly/idb-nightly.timer ~/.config/systemd/user/
    systemctl --user daemon-reload
    systemctl --user enable --now idb-nightly.timer

Check:

    systemctl --user list-timers idb-nightly.timer
    journalctl --user -u idb-nightly.service

Remove:

    systemctl --user disable --now idb-nightly.timer
